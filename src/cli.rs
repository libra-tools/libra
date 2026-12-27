//! CLI entry for Libra.
//!
//! Defines the clap subcommand grammar, performs cross-cutting preflight (locating the
//! repository database and pinning the global hash algorithm to whatever is recorded
//! in `core.objectformat`), and dispatches every parsed command to its `command::*`
//! handler.
//!
//! Because every subcommand reads or writes objects whose hash kind must match the
//! repository's recorded `core.objectformat`, this module is the single point where
//! that global is configured before any handler runs.

use std::{
    env,
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

use clap::{
    CommandFactory, Parser, Subcommand,
    error::{ContextKind, ContextValue, ErrorKind},
};
use git_internal::hash::{HashKind, set_hash_kind};
use sea_orm::{ConnectionTrait, Statement};

use crate::{
    command,
    internal::{config::ConfigKv, db},
    utils,
    utils::{
        error::{CliError, CliResult},
        output::OutputConfig,
    },
};

// The `media` command (lore.md §6) is a cfg-gated `Commands` variant, so its
// Command-Groups entry must appear ONLY under `--features fastcdc` — otherwise
// the default-features compat matrix (which cross-checks every listed command
// against the real CLI surface) would see a command that does not exist. A
// cfg-selected macro fragment splices it into the Working Tree row.
#[cfg(feature = "fastcdc")]
macro_rules! media_group_entry {
    () => {
        ", media"
    };
}
#[cfg(not(feature = "fastcdc"))]
macro_rules! media_group_entry {
    () => {
        ""
    };
}

const ROOT_AFTER_HELP: &str = concat!(
    "\
Command Groups:
  Repository Setup        init, clone, config, completions, version
  Working Tree            status, add, rm, mv, restore, clean, stash, dirty, layer, sparse-view, sparse-checkout, hydrate",
    media_group_entry!(),
    ", lfs, ls-files, check-ignore, check-attr, check-mailmap, worktree, submodule
  History Inspection      log, shortlog, show, show-ref, show-branch, format-patch, ls-remote, ls-tree, diff, range-diff, grep, blame, describe, name-rev, notes, archive, revision
  Commit And Branching    commit, branch, switch, checkout, tag, merge, mergetool, rebase, reset, cherry-pick, revert, am, rerere, metadata
  Remote And Cloud        remote, fetch, pull, push, open, cloud, cache, credential, bundle, auth, login, logout, whoami, mega2
  AI And Automation       automation, memory, sandbox, agent, review, investigate, service
  Maintenance And Plumbing fsck, gc, prune, maintenance, repack, pack-refs, commit-graph, logfile, upgrade, cat-file, hash-object, write-tree, mktree, mktag, read-tree, checkout-index, update-index, update-ref, merge-tree, merge-file, merge-base, fmt-merge-msg, apply, mailinfo, diff-tree, diff-index, diff-files, diff-pairs, fast-export, fast-import, replace, verify-commit, verify-pack, count-objects, rev-parse, rev-list, symbolic-ref, var, reflog, bisect, for-each-ref, commit-tree, file, alternates, deps
  Desktop                 ui

Help Topics:
  error-codes  Print the stable CLI error code table (`libra help error-codes`)

Output Examples:
  libra --json status                  Pretty JSON envelope on stdout
  libra --json=ndjson log              One-line-per-event newline-delimited JSON
  libra --machine status               Compact JSON; suppresses progress/decoration
  libra --quiet --exit-code-on-warning Silent run; non-zero exit (9) if warnings occurred
  libra --color=never log              Force-disable colors (also via NO_COLOR=1)
  libra -c <key>=<value> <cmd>         Pass a single-invocation configuration override

For per-command flags, see `libra <cmd> --help`.
"
);

const ERROR_CODES_HELP: &str = include_str!("../docs/error-codes.md");
const CLOUD_GLOBAL_CONFIG_KEYS: &[&str] = &[
    "LIBRA_D1_ACCOUNT_ID",
    "LIBRA_D1_API_TOKEN",
    "LIBRA_D1_DATABASE_ID",
];

// Libra's CLI dispatcher mutates process-global CWD/hash/output state and the
// object-index queue is process-global as well. Serializing public `exec_async`
// invocations keeps each command's drain/warning accounting isolated instead of
// attributing a sibling invocation's terminal index failure to the wrong caller.
static CLI_INVOCATION_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Read the repository's `core.objectformat` and pin the global hash algorithm.
///
/// Functional scope:
/// - Opens the SQLite database at `<storage>/<DATABASE>` and reads
///   `core.objectformat`, defaulting to `"sha1"` when the row is absent.
/// - Calls `git_internal::hash::set_hash_kind` so every object hashed by the rest of
///   the process matches the repository's storage format.
///
/// Boundary conditions:
/// - Returns a fatal error when the database file is missing — every non-`init`,
///   non-`clone` command requires a repository, and silently continuing would hash
///   objects with the wrong algorithm.
/// - Returns a fatal error when the database cannot be opened (permissions, disk
///   corruption) so the user sees the underlying message instead of a downstream
///   panic.
/// - Currently accepts only `"sha1"` and `"sha256"`; anything else is rejected with a
///   fatal error.
///
/// Route CLI backend selection and manifest/migration validation through
/// `crate::storage::backend::StorageBackendKind::resolve` (`RB-16` AC5–AC6).
///
/// Before `RB-29a` unlocks `REDB_RUNTIME_UNLOCKED`, any request asking for
/// `LIBRA_STORAGE_BACKEND=redb` (or targeting a `redb` repo through the
/// production CLI entry) returns `LBR-CLI-003` (`CliInvalidArguments`).
pub(crate) fn resolve_cli_storage_backend(
    storage: Option<&Path>,
) -> CliResult<crate::storage::StorageBackendKind> {
    let result = match storage {
        Some(path) => crate::storage::backend::StorageBackendKind::resolve(path),
        None => crate::storage::backend::StorageBackendKind::resolve_without_repo(),
    };
    result.map_err(CliError::from)
}

async fn set_local_hash_kind_for_storage(storage: &Path) -> CliResult<()> {
    let backend = crate::storage::runtime::detect_repo_backend(storage).map_err(CliError::from)?;
    let object_format = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(storage)
                .await
                .map_err(CliError::from)?;
            ConfigKv::get_with_store(&*store, "core.objectformat")
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to read core.objectformat from repository store '{}': {}",
                        storage.display(),
                        e
                    ))
                })?
                .map(|e| e.value)
                .unwrap_or_else(|| "sha1".to_string())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = storage.join(utils::util::DATABASE);
            if !db_path.exists() {
                return Err(CliError::fatal(format!(
                    "repository database not found at '{}'",
                    db_path.display()
                )));
            }

            let db_conn = db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open repository database '{}': {}",
                        db_path.display(),
                        e
                    ))
                })?;
            ConfigKv::get_with_conn(&db_conn, "core.objectformat")
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to read core.objectformat from repository database '{}': {}",
                        db_path.display(),
                        e
                    ))
                })?
                .map(|e| e.value)
                .unwrap_or_else(|| "sha1".to_string())
        }
    };

    validate_repository_format_for_storage(storage, backend, false, &object_format).await?;
    set_hash_kind_from_object_format(object_format)
}

async fn set_local_hash_kind_for_storage_without_schema_guard(storage: &Path) -> CliResult<()> {
    let backend = crate::storage::runtime::detect_repo_backend(storage).map_err(CliError::from)?;
    let object_format = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(storage)
                .await
                .map_err(CliError::from)?;
            ConfigKv::get_with_store(&*store, "core.objectformat")
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to read core.objectformat from repository store '{}': {}",
                        storage.display(),
                        e
                    ))
                })?
                .map(|e| e.value)
                .unwrap_or_else(|| "sha1".to_string())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = storage.join(utils::util::DATABASE);
            if !db_path.exists() {
                return Err(CliError::fatal(format!(
                    "repository database not found at '{}'",
                    db_path.display()
                )));
            }

            let db_conn = db::open_database_without_migrations(&db_path)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open repository database '{}': {}",
                        db_path.display(),
                        e
                    ))
                })?;
            read_schema_free_object_format(&db_conn, &db_path).await?
        }
    };

    validate_repository_format_for_storage(storage, backend, true, &object_format).await?;
    set_hash_kind_from_object_format(object_format)
}

static SKIP_REPOSITORY_FORMAT_VALIDATION: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

async fn validate_repository_format_for_storage(
    storage: &Path,
    backend: crate::storage::StorageBackendKind,
    without_schema_guard: bool,
    core_objectformat: &str,
) -> CliResult<()> {
    if SKIP_REPOSITORY_FORMAT_VALIDATION.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(());
    }
    let (version, extensions): (Option<String>, Vec<(String, String)>) = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(storage)
                .await
                .map_err(CliError::from)?;
            let version = ConfigKv::get_with_store(&*store, "core.repositoryformatversion")
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository format: {error}"))
                })?
                .map(|entry| entry.value);
            let extensions = ConfigKv::get_by_prefix_with_store(&*store, "extensions.")
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository extensions: {error}"))
                })?
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();
            (version, extensions)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = storage.join(utils::util::DATABASE);
            let connection = if without_schema_guard {
                db::open_database_without_migrations(&db_path).await
            } else {
                db::get_db_conn_instance_for_path(&db_path).await
            }
            .map_err(|error| {
                CliError::fatal(format!("failed to open repository database: {error}"))
            })?;
            if without_schema_guard {
                use sea_orm::{ConnectionTrait, Statement};
                let has_config_kv = connection
                    .query_one_raw(Statement::from_sql_and_values(
                        connection.get_database_backend(),
                        "SELECT 1 FROM sqlite_master WHERE type = ? AND name = ? LIMIT 1",
                        ["table".into(), "config_kv".into()],
                    ))
                    .await
                    .map_err(|error| {
                        CliError::fatal(format!("failed to inspect repository database: {error}"))
                    })?
                    .is_some();
                if !has_config_kv {
                    return Ok(());
                }
            }
            let version = ConfigKv::get_with_conn(&connection, "core.repositoryformatversion")
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository format: {error}"))
                })?
                .map(|entry| entry.value);
            let extensions = ConfigKv::get_by_prefix_with_conn(&connection, "extensions.")
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read repository extensions: {error}"))
                })?
                .into_iter()
                .map(|entry| (entry.key, entry.value))
                .collect();
            (version, extensions)
        }
    };
    let version = version
        .as_deref()
        .unwrap_or("0")
        .parse::<u32>()
        .map_err(|_| {
            CliError::fatal("unsupported core.repositoryformatversion".to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt)
        })?;
    if version > 1 {
        return Err(
            CliError::fatal(format!("unsupported repository format version {version}"))
                .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt),
        );
    }
    if version == 0 {
        if let Some((key, _)) = extensions
            .iter()
            .find(|(key, _)| key == "extensions.objectformat" || key == "extensions.refstorage")
        {
            return Err(CliError::fatal(format!(
                "repo version is 0, but v1-only extension found: {key}"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt));
        }
        return Ok(());
    }
    for (key, value) in extensions {
        match key.to_ascii_lowercase().as_str() {
            "extensions.objectformat" => {
                let Ok(parsed) = crate::internal::object_format::parse_config_value(&value) else {
                    return Err(CliError::fatal(format!(
                        "invalid value for 'extensions.objectformat': {value}"
                    ))
                    .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt));
                };
                if crate::internal::object_format::as_str(parsed) != core_objectformat {
                    return Err(CliError::fatal(format!(
                        "extensions.objectformat '{value}' does not match core.objectformat '{core_objectformat}'"
                    ))
                    .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt));
                }
            }
            "extensions.refstorage" => match value.as_str() {
                "files" | "reftable" => {}
                other => {
                    return Err(CliError::fatal(format!(
                        "invalid value for 'extensions.refstorage': {other}"
                    ))
                    .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt));
                }
            },
            "extensions.partialclone" => {
                if value.trim().is_empty() {
                    return Err(
                        CliError::fatal(format!("invalid value for '{key}': {value}"))
                            .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt),
                    );
                }
            }
            // Git's built-in test/no-op extensions (`t0410#3`): valid in v1 repos.
            "extensions.noop" | "extensions.noop-without-value" => {}
            _ => {
                return Err(CliError::fatal(format!(
                    "repo version is 1, but extension '{key}' is not supported"
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt));
            }
        }
    }
    Ok(())
}

async fn read_schema_free_object_format(
    db_conn: &sea_orm::DatabaseConnection,
    db_path: &Path,
) -> CliResult<String> {
    let has_config_kv = db_conn
        .query_one_raw(Statement::from_sql_and_values(
            db_conn.get_database_backend(),
            "SELECT 1 FROM sqlite_master WHERE type = ? AND name = ? LIMIT 1",
            ["table".into(), "config_kv".into()],
        ))
        .await
        .map_err(|e| {
            CliError::fatal(format!(
                "failed to inspect repository database '{}': {}",
                db_path.display(),
                e
            ))
        })?
        .is_some();

    if !has_config_kv {
        return Ok("sha1".to_string());
    }

    let row = db_conn
        .query_one_raw(Statement::from_sql_and_values(
            db_conn.get_database_backend(),
            "SELECT value FROM config_kv WHERE key = ? ORDER BY id DESC LIMIT 1",
            ["core.objectformat".into()],
        ))
        .await
        .map_err(|e| {
            CliError::fatal(format!(
                "failed to read core.objectformat from repository database '{}': {}",
                db_path.display(),
                e
            ))
        })?;

    match row {
        Some(row) => row.try_get_by_index(0).map_err(|e| {
            CliError::fatal(format!(
                "failed to decode core.objectformat from repository database '{}': {}",
                db_path.display(),
                e
            ))
        }),
        None => Ok("sha1".to_string()),
    }
}

fn set_hash_kind_from_object_format(object_format: String) -> CliResult<()> {
    let hash_kind = crate::internal::object_format::parse_config_value(&object_format)
        .map_err(|_| CliError::fatal(format!("unsupported object format: '{object_format}'")))?;
    set_hash_kind(hash_kind);
    Ok(())
}

/// Remove leading global `--git-dir`/`--work-tree` (equals or space form) from
/// an argv used only for output-mode/error rendering. Only options before the
/// subcommand are scanned, preserving exact `OsString` token positions (never
/// dropping non-UTF-8 tokens) and respecting root `-c`/`-C`/`--max-connections`/
/// `--namespace` operand boundaries.
pub fn sanitize_git_dir_and_work_tree_argv(argv: &[std::ffi::OsString]) -> Vec<std::ffi::OsString> {
    let mut out = Vec::with_capacity(argv.len());
    let mut index = 0;
    if let Some(first) = argv.first()
        && first.as_encoded_bytes().first() != Some(&b'-')
    {
        out.push(first.clone());
        index = 1;
    }
    while index < argv.len() {
        let raw = &argv[index];
        let Some(text) = raw.to_str() else {
            let bytes = raw.as_encoded_bytes();
            if bytes.starts_with(b"--git-dir=") || bytes.starts_with(b"--work-tree=") {
                index += 1;
                continue;
            }
            if bytes.first() == Some(&b'-') {
                // Joined non-UTF-8 root option (e.g. `-c<bytes>`, `-C<bytes>`,
                // `--opt=<bytes>`): preserve it in place and keep scanning root flags.
                out.push(raw.clone());
                index += 1;
                continue;
            }
            out.extend_from_slice(&argv[index..]);
            break;
        };
        if text == "--" || !text.starts_with('-') {
            out.extend_from_slice(&argv[index..]);
            break;
        }
        if text == "--git-dir" || text == "--work-tree" {
            index = (index + 2).min(argv.len());
            continue;
        }
        if text.starts_with("--git-dir=") || text.starts_with("--work-tree=") {
            index += 1;
            continue;
        }
        if matches!(
            text,
            "-c" | "-C" | "--max-connections" | "--namespace" | "--attr-source"
        ) {
            out.push(argv[index].clone());
            if let Some(value) = argv.get(index + 1) {
                out.push(value.clone());
            }
            index = (index + 2).min(argv.len());
            continue;
        }
        if (text.starts_with("-c") || text.starts_with("-C")) && text.len() > 2 {
            out.push(argv[index].clone());
            index += 1;
            continue;
        }
        if text.starts_with('-')
            && !text.starts_with("--")
            && !text.starts_with("-J=")
            && text.len() > 2
        {
            let short_rest = &text[1..];
            let mut consumes_next = false;
            let mut valid_cluster = true;
            for (offset, ch) in short_rest.char_indices() {
                match ch {
                    'q' | 'J' => {}
                    'c' | 'C' => {
                        consumes_next = short_rest[offset + ch.len_utf8()..].is_empty();
                        break;
                    }
                    _ => {
                        valid_cluster = false;
                        break;
                    }
                }
            }
            if valid_cluster && consumes_next {
                out.push(argv[index].clone());
                if let Some(value) = argv.get(index + 1) {
                    out.push(value.clone());
                }
                index = (index + 2).min(argv.len());
                continue;
            }
        }
        if text == "--progress" {
            out.push(argv[index].clone());
            let consumes_next = argv.get(index + 1).is_some_and(|next| match next.to_str() {
                Some(v) => v != "clone" && !v.starts_with('-'),
                None => next.as_encoded_bytes().first() != Some(&b'-'),
            });
            if consumes_next {
                out.push(argv[index + 1].clone());
                index = (index + 2).min(argv.len());
            } else {
                index += 1;
            }
            continue;
        }
        out.push(argv[index].clone());
        index += 1;
    }
    out
}

static ERROR_RENDER_ARGV: std::sync::Mutex<Option<Vec<std::ffi::OsString>>> =
    std::sync::Mutex::new(None);

fn remember_error_render_argv(argv: &[std::ffi::OsString]) {
    if let Ok(mut slot) = ERROR_RENDER_ARGV.lock() {
        *slot = Some(argv.to_vec());
    }
}

/// Expanded argv for error rendering after an alias was substituted.
pub fn error_render_argv() -> Option<Vec<std::ffi::OsString>> {
    ERROR_RENDER_ARGV.lock().ok().and_then(|slot| slot.clone())
}

enum AliasExpansionOutcome {
    Argv(Vec<std::ffi::OsString>),
    Shell(crate::internal::config::ShellAliasInvocation),
}

async fn expand_git_aliases(
    mut argv: Vec<std::ffi::OsString>,
    root_cmd: &clap::Command,
) -> CliResult<AliasExpansionOutcome> {
    use crate::internal::config::{
        prepare_shell_alias_invocation, resolve_alias_value_with_git_fallback,
    };

    let is_builtin = |name: &str| {
        root_cmd
            .get_subcommands()
            .any(|sub| sub.get_name() == name || sub.get_all_aliases().any(|alias| alias == name))
    };

    // Collect any inline leading `-c <key>=<value>` specs before the subcommand so
    // `libra -c alias.foo='!echo hi' foo` resolves before clap parses `cli_config_overrides`.
    let inline_overrides = collect_leading_cli_config_overrides(&argv)?;
    let resolve_alias = |name: &str| {
        let inline = inline_overrides.clone();
        let name_owned = name.to_string();
        async move {
            let fut = resolve_alias_value_with_git_fallback(&name_owned);
            if inline.is_empty() {
                fut.await
            } else {
                crate::internal::config::with_cli_config_overrides(std::sync::Arc::new(inline), fut)
                    .await
            }
        }
    };

    for _ in 0..16 {
        let Some((cmd_idx, after_sep)) = find_subcommand_index(&argv) else {
            break;
        };
        if after_sep {
            break;
        }
        let Some(name) = argv.get(cmd_idx).and_then(|arg| arg.to_str()) else {
            break;
        };
        if name.starts_with('-')
            || is_builtin(name)
            || lookup_declined_top_level_command(name).is_some()
        {
            break;
        }
        let Some(value) = resolve_alias(name).await.map_err(|error| {
            CliError::fatal(format!("failed to read alias.{name}: {error}"))
                .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed)
        })?
        else {
            break;
        };
        if value.starts_with('!') {
            let extra_args = argv[cmd_idx + 1..].to_vec();
            return Ok(AliasExpansionOutcome::Shell(
                prepare_shell_alias_invocation(&value, extra_args),
            ));
        }
        let expanded = tokenize_alias_value(&value).map_err(|message| {
            CliError::command_usage(format!("invalid alias '{name}': {message}"))
                .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
        })?;
        argv.splice(
            cmd_idx..=cmd_idx,
            expanded.into_iter().map(std::ffi::OsString::from),
        );
    }

    if let Some((cmd_idx, false)) = find_subcommand_index(&argv)
        && let Some(name) = argv.get(cmd_idx).and_then(|arg| arg.to_str())
        && !name.starts_with('-')
        && !is_builtin(name)
        && lookup_declined_top_level_command(name).is_none()
        && resolve_alias(name).await.ok().flatten().is_some()
    {
        return Err(
            CliError::command_usage("alias expansion exceeded 16 levels".to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments),
        );
    }
    Ok(AliasExpansionOutcome::Argv(argv))
}

fn collect_leading_cli_config_overrides(
    argv: &[std::ffi::OsString],
) -> CliResult<crate::internal::config::CliConfigOverrides> {
    let Some((limit, _)) = find_subcommand_index(argv) else {
        return Ok(crate::internal::config::CliConfigOverrides::default());
    };
    let mut specs = Vec::new();
    let mut i = 1usize;
    while i < limit {
        let Some(arg) = argv[i].to_str() else {
            i += 1;
            continue;
        };
        if arg == "-c" {
            if let Some(val) = argv.get(i + 1).and_then(|v| v.to_str()) {
                specs.push(val.to_string());
            }
            i += 2;
            continue;
        }
        if let Some(rest) = arg.strip_prefix("-c") {
            let spec = rest.strip_prefix('=').unwrap_or(rest);
            specs.push(spec.to_string());
        }
        i += 1;
    }
    if specs.is_empty() {
        return Ok(crate::internal::config::CliConfigOverrides::default());
    }
    crate::internal::config::CliConfigOverrides::parse_all(&specs).map_err(|err| {
        CliError::command_usage(err.to_string())
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
    })
}

fn execute_shell_alias(inv: crate::internal::config::ShellAliasInvocation) -> CliResult<()> {
    let mut cmd = crate::internal::config::build_shell_alias_command(&inv).map_err(|err| {
        CliError::command_usage(format!("invalid shell alias invocation: {err}"))
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
    })?;
    crate::utils::trace::propagate_trace_env(&mut cmd);
    crate::utils::trace::emit_shell_alias_trace(
        cmd.get_program(),
        &inv.shell_body,
        &inv.extra_args,
    );
    let status = cmd.status().map_err(|err| {
        CliError::fatal(format!("failed to execute shell alias: {err}"))
            .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed)
    })?;
    if status.success() {
        return Ok(());
    }
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|sig| 128 + sig))
            .unwrap_or(1)
    };
    #[cfg(not(unix))]
    let code = status.code().unwrap_or(1);
    Err(CliError::silent_exit(code))
}

fn tokenize_alias_value(value: &str) -> Result<Vec<String>, &'static str> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = value.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
                started = true;
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    started = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                _ => current.push(ch),
            },
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    started = true;
                }
                '\\' => {
                    started = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if started {
                        tokens.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                _ => {
                    current.push(ch);
                    started = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err("unclosed quote");
    }
    if started {
        tokens.push(current);
    }
    Ok(tokens)
}

fn extract_git_dir_and_work_tree_overrides(
    mut argv: Vec<std::ffi::OsString>,
    root_cmd: &clap::Command,
) -> CliResult<Vec<std::ffi::OsString>> {
    let mut git_dir = None;
    let mut work_tree = None;
    let mut index = 1;
    while index < argv.len() {
        let text = argv[index].to_string_lossy().into_owned();
        if text == "--" || !text.starts_with('-') {
            break;
        }
        if text == "--git-dir" || text == "--work-tree" {
            let is_git_dir = text == "--git-dir";
            if index + 1 >= argv.len() {
                return Err(CliError::command_usage(format!("{text} requires a path"))
                    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments));
            }
            let value = argv.remove(index + 1);
            argv.remove(index);
            if is_git_dir {
                git_dir = Some(std::path::PathBuf::from(value));
            } else {
                work_tree = Some(std::path::PathBuf::from(value));
            }
            continue;
        }
        if let Some(value) = text.strip_prefix("--git-dir=") {
            if value.is_empty() {
                return Err(
                    CliError::command_usage("--git-dir= requires a path".to_string())
                        .with_stable_code(
                            crate::utils::error::StableErrorCode::CliInvalidArguments,
                        ),
                );
            }
            git_dir = Some(std::path::PathBuf::from(value));
            argv.remove(index);
            continue;
        }
        if let Some(value) = text.strip_prefix("--work-tree=") {
            if value.is_empty() {
                return Err(
                    CliError::command_usage("--work-tree= requires a path".to_string())
                        .with_stable_code(
                            crate::utils::error::StableErrorCode::CliInvalidArguments,
                        ),
                );
            }
            work_tree = Some(std::path::PathBuf::from(value));
            argv.remove(index);
            continue;
        }
        if text == "--progress" {
            let consumes_next = argv
                .get(index + 1)
                .and_then(|next| next.to_str())
                .is_some_and(|next| next != "clone" && !next.starts_with('-'));
            index = if consumes_next {
                (index + 2).min(argv.len())
            } else {
                index + 1
            };
            continue;
        }
        if root_option_takes_separate_value(root_cmd, &text) {
            index = (index + 2).min(argv.len());
            continue;
        }
        index += 1;
    }
    if git_dir.is_none()
        && let Some(value) = std::env::var_os("GIT_DIR")
        && !value.is_empty()
    {
        git_dir = Some(std::path::PathBuf::from(value));
    }
    if work_tree.is_none()
        && let Some(value) = std::env::var_os("GIT_WORK_TREE")
        && !value.is_empty()
    {
        work_tree = Some(std::path::PathBuf::from(value));
    }
    if let Some(git_dir) = git_dir {
        let git_dir = if git_dir.is_absolute() {
            git_dir
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&git_dir))
                .unwrap_or(git_dir)
        };
        if !git_dir.is_dir() {
            return Err(CliError::repo_not_found());
        }
        crate::utils::util::set_global_git_dir_override(git_dir);
    }
    if let Some(work_tree) = work_tree {
        let work_tree = if work_tree.is_absolute() {
            work_tree
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&work_tree))
                .unwrap_or(work_tree)
        };
        if !work_tree.is_dir() {
            return Err(CliError::fatal(format!(
                "cannot use '{}' as a work tree: not a directory",
                work_tree.display()
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed));
        }
        crate::utils::util::set_global_work_tree_override(work_tree);
    }
    Ok(argv)
}

fn strip_empty_leading_dash_c(mut argv: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    if argv.len() >= 3
        && argv.get(1).is_some_and(|arg| arg == "-C")
        && argv.get(2).is_some_and(|arg| arg.is_empty())
    {
        argv.drain(1..=2);
    }
    argv
}

#[cfg(feature = "storage-redb")]
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nchannel: beta (default storage: redb)"
);

#[cfg(not(feature = "storage-redb"))]
const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    "\nchannel: stable (default storage: sqlite)"
);

/// Build the live compiled root `clap::Command` tree (read-only).
///
/// Used by completion metadata validation and coverage guards so every check
/// inspects the exact compiled CLI surface without duplicating any parser.
pub fn build_cli_command() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

// The Cli struct represents the root of the command line interface.
#[derive(Parser, Debug)]
#[command(
    about = "Libra: An AI native version control system for monorepo and trunk-based development.",
    version = env!("CARGO_PKG_VERSION"),
    long_version = LONG_VERSION,
    after_help = ROOT_AFTER_HELP,
    arg_required_else_help = true,
)]
pub(crate) struct RootArgs<C: Subcommand> {
    /// Change to this directory before running the command (Git's leading `-C`).
    #[arg(short = 'C', value_name = "PATH", action = clap::ArgAction::Append)]
    current_dir: Vec<std::path::PathBuf>,

    /// Pass a configuration parameter for this invocation only (repeatable,
    /// before the subcommand). Accepts `-c <key>=<value>`, `-c<key>=<value>`,
    /// or valueless `-c <key>`; the last occurrence for a given key wins.
    #[arg(
        short = 'c',
        value_name = "key>=<value",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true,
    )]
    config_overrides: Vec<String>,

    /// Treat the current directory as a bare repository for this invocation
    /// (Git's global `--bare`).
    #[arg(long = "bare")]
    bare: bool,

    /// Read `.gitattributes` from this tree-ish instead of the working tree
    /// (Git's global `--attr-source=<tree-ish>`, overrides `GIT_ATTR_SOURCE`).
    #[arg(long = "attr-source", value_name = "TREE-ISH")]
    attr_source: Option<String>,

    /// Do not use replacement refs to replace repository objects
    /// (Git's global `--no-replace-objects`).
    #[arg(long = "no-replace-objects")]
    no_replace_objects: bool,

    /// Do not fetch missing objects from promisor remotes on demand
    /// (Git's global `--no-lazy-fetch`).
    #[arg(long = "no-lazy-fetch")]
    no_lazy_fetch: bool,

    /// Emit machine-readable JSON to stdout.
    /// Use `--json` alone for pretty output, or `--json=compact` / `--json=ndjson`
    /// to select an alternative layout.  The `=` is required when specifying a format
    /// so that the subcommand name is not consumed as the value.
    #[arg(
        long,
        short = 'J',
        global = true,
        value_name = "FORMAT",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "pretty",
        value_parser = ["pretty", "compact", "ndjson"],
    )]
    json: Option<String>,

    /// Strict machine mode.
    /// Implies --json=ndjson --no-pager --color=never --quiet.
    /// Disables all prompts and decorative text.
    #[arg(long, global = true)]
    machine: bool,

    /// Disable automatic pager (less) for long output.
    #[arg(long, global = true)]
    no_pager: bool,

    /// When to use terminal colors (default: auto). `--color` without a value
    /// means `always` (Git's `--color[=<when>]`); the `=` is required when a
    /// value is given so `libra --color <subcommand>` never swallows the
    /// subcommand.
    /// Also respects the NO_COLOR environment variable (see <https://no-color.org>).
    #[arg(
        long,
        global = true,
        value_name = "WHEN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "always",
        value_parser = ["auto", "never", "always"],
    )]
    color: Option<String>,

    /// Disable terminal colors.
    /// Equivalent to --color=never and takes precedence over --color.
    #[arg(long, global = true)]
    no_color: bool,

    /// Suppress standard stdout output; keep warnings/errors on stderr.
    /// This includes primary command results, unlike some Git per-command
    /// `--quiet` flags that only suppress informational chatter.
    #[arg(long, short = 'q', global = true, overrides_with = "quiet")]
    quiet: bool,

    /// Return non-zero exit code (exit 9) when a warning is emitted.
    #[arg(long, global = true)]
    exit_code_on_warning: bool,

    /// Control progress output for long-running operations.
    /// `json` emits NDJSON progress events; `text` shows a human-friendly bar;
    /// `none` suppresses progress entirely. For `clone`, a bare `--progress` is
    /// a boolean flag that does not consume the URL; use `--progress=<MODE>` for
    /// an explicit mode. The legacy tokens `json`, `text`, `none`, and `auto`
    /// immediately after a bare clone `--progress` are still consumed as modes;
    /// separate a source with one of those exact names using `--`.
    #[arg(
        long,
        global = true,
        value_name = "MODE",
        default_value = "auto",
        value_parser = ["json", "text", "none", "auto"],
    )]
    progress: String,

    /// fsync object writes (and their parent directories) for power-loss
    /// durability, at the cost of write throughput. Recovery-critical sequencer
    /// state is always fsynced regardless of this flag. Also settable via
    /// `LIBRA_SYNC_DATA=1`.
    #[arg(long, global = true)]
    sync_data: bool,

    /// Read objects from the local store only; never fetch from the configured
    /// durable tier (a needed remote object becomes a clear error). This is
    /// Libra's spelling of Lore's `--offline`/`--local` read policy as a single
    /// collision-free global flag (a global `--local`/`--remote` would clash with
    /// `config`/`clone`/`agent` options). For the `remote`-refresh policy use
    /// `LIBRA_READ_POLICY=remote`. No-op for local-only repositories.
    #[arg(long, global = true)]
    offline: bool,

    /// Maximum number of concurrent remote connections/requests (bounds fan-out
    /// on large repos / CI so connections are not exhausted). A positive integer;
    /// `0` is treated as `1`. Also settable via `LIBRA_MAX_CONNECTIONS`
    /// (flag wins). Default 16. No-op for purely local operations.
    #[arg(long, global = true, value_name = "N")]
    max_connections: Option<usize>,

    /// Treat all pathspecs as literal (no glob, no `:(magic)`). Also settable
    /// via `GIT_LITERAL_PATHSPECS`. Overridden by `--no-literal-pathspecs`.
    #[arg(long, global = true, overrides_with = "no_literal_pathspecs")]
    literal_pathspecs: bool,

    /// Cancel `--literal-pathspecs` / `GIT_LITERAL_PATHSPECS` for this
    /// invocation (last flag wins).
    #[arg(long, global = true, overrides_with = "literal_pathspecs")]
    no_literal_pathspecs: bool,

    /// Set the Git ref namespace for hidden server plumbing commands
    /// (`receive-pack`, `upload-pack`). Overrides `GIT_NAMESPACE` (including
    /// `--namespace=""` to clear an inherited environment variable).
    #[arg(long = "namespace", global = true, hide = true, value_name = "PATH")]
    namespace: Option<String>,

    #[command(subcommand)]
    command: C,
}

pub(crate) type Cli = RootArgs<Commands>;

// Installed callbacks always start with the literal `hooks`. Reuse the
// complete root options and provider grammar without constructing every
// unrelated subcommand. Global prefixes and aliases use the full grammar.
#[derive(Subcommand)]
enum HookEntry {
    #[command(
        about = "Compatibility entry for hook configurations installed by `libra agent enable`",
        hide = true
    )]
    Hooks(command::hooks::HooksArgs),
}

fn invocation_command(argv: &[std::ffi::OsString]) -> clap::Command {
    if argv.get(1).is_some_and(|arg| arg == "hooks") {
        RootArgs::<HookEntry>::command()
    } else {
        Cli::command()
    }
}

/// The Commands enum represents the subcommands that can be used with the CLI.
/// subcommand's execute and args are defined in `command` module
// G-03: the clap derive generates large per-variant parsers; boxing every
// variant would obscure the CLI definition for no runtime benefit.
#[allow(
    unknown_lints,
    clippy::large_enum_variant,
    clippy::large_unopt_stack_frames
)]
#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    // Each variant of the enum represents a subcommand.
    // The about attribute provides a brief description of the subcommand.
    // The arguments of the subcommand are defined in the command module.
    #[command(about = "Initialize a new repository")]
    Init(command::init::InitArgs),
    #[command(about = "Clone a repository into a new directory")]
    Clone(command::clone::CloneArgs),
    #[command(about = "Manage repository configurations", alias = "cfg")]
    Config(command::config::ConfigArgs),

    #[command(about = "Show the working tree status", alias = "st")]
    Status(command::status::StatusArgs),
    #[command(about = "Add file contents to the index")]
    Add(command::add::AddArgs),
    #[command(
        about = "Remove files from the working tree and from the index",
        alias = "remove",
        alias = "delete"
    )]
    Rm(command::remove::RemoveArgs),
    #[command(about = "Move or rename a file, a directory, or a symlink")]
    Mv(command::mv::MvArgs),
    #[command(about = "Restore working tree files", alias = "unstage")]
    Restore(command::restore::RestoreCliArgs),
    #[command(about = "Remove untracked files from the working tree")]
    Clean(command::clean::CleanArgs),
    #[command(
        subcommand,
        about = "Stash the changes in a dirty working directory away",
        after_help = command::stash::STASH_EXAMPLES
    )]
    Stash(Stash),
    #[command(
        subcommand,
        about = "Large File Storage",
        after_help = command::lfs::LFS_EXAMPLES
    )]
    Lfs(command::lfs::LfsCmds),
    #[command(
        about = "Show information about tracked and untracked files",
        after_help = command::ls_files::LS_FILES_EXAMPLES
    )]
    LsFiles(command::ls_files::LsFilesArgs),
    #[command(
        about = "Manage multiple working trees attached to this repository",
        alias = "wt",
        after_help = command::worktree::WORKTREE_EXAMPLES
    )]
    Worktree(command::worktree::WorktreeArgs),
    #[command(
        about = "Initialize, update or inspect submodules",
        after_help = command::submodule::SUBMODULE_EXAMPLES
    )]
    Submodule(command::submodule::SubmoduleArgs),

    #[command(about = "Show commit logs", alias = "hist", alias = "history")]
    Log(command::log::LogArgs),
    #[command(
        about = "Inspect the tracing log-file configuration",
        after_help = command::logfile::LOGFILE_EXAMPLES
    )]
    Logfile(command::logfile::LogfileArgs),
    #[command(
        about = "Check the signed release channel and upgrade libra itself (Libra extension)",
        after_help = command::upgrade::UPGRADE_EXAMPLES
    )]
    Upgrade(command::upgrade::UpgradeArgs),
    #[command(
        about = "Open the Libra desktop window (Libra extension)",
        after_help = command::ui::UI_EXAMPLES
    )]
    Ui(command::ui::UiArgs),
    #[command(
        about = "Inspect the tiered-storage / LRU cache configuration",
        after_help = command::cache::CACHE_EXAMPLES
    )]
    Cache(command::cache::CacheArgs),
    #[command(
        about = "Manage local, never-committed working-tree overlays (Libra extension)",
        after_help = command::layer::LAYER_EXAMPLES
    )]
    Layer(command::layer::LayerArgs),
    #[command(
        about = "Object-level operations incl. payload obliteration (Libra extension)",
        after_help = command::file::FILE_EXAMPLES
    )]
    File(command::file::FileArgs),
    #[command(
        about = "Manage object alternates — borrow objects from a shared store (Libra extension)",
        after_help = command::alternates::ALTERNATES_EXAMPLES
    )]
    Alternates(command::alternates::AlternatesArgs),
    #[command(
        about = "Manage the file dependency graph (Libra extension)",
        after_help = command::deps::DEPS_EXAMPLES
    )]
    Deps(command::deps::DepsArgs),
    #[command(
        about = "Hydrate working-tree content on demand (Libra extension)",
        after_help = command::hydrate::HYDRATE_EXAMPLES
    )]
    Hydrate(command::hydrate::HydrateArgs),
    #[cfg(feature = "fastcdc")]
    #[command(
        about = "FastCDC LFS media chunking client (Libra extension, lore.md §6)",
        after_help = command::media::MEDIA_EXAMPLES
    )]
    Media(command::media::MediaArgs),
    #[command(
        name = "sparse-view",
        about = "Manage the read-only sparse view filter over ls-files/diff (Libra extension)",
        after_help = command::sparse_view::SPARSE_VIEW_EXAMPLES
    )]
    SparseView(command::sparse_view::SparseViewArgs),
    #[command(
        name = "sparse-checkout",
        about = "Reduce your working tree to a subset of tracked files",
        after_help = command::sparse_checkout::SPARSE_CHECKOUT_EXAMPLES
    )]
    SparseCheckout(command::sparse_checkout::SparseCheckoutArgs),
    #[command(
        about = "Branch/repo metadata key-value store (Libra extension)",
        after_help = command::metadata::METADATA_EXAMPLES
    )]
    Metadata(command::metadata::MetadataArgs),
    #[command(
        about = "Inspect or rebuild the deterministic Agent development-history projection",
        after_help = command::memory::MEMORY_EXAMPLES
    )]
    Memory(command::memory::MemoryArgs),
    #[command(
        about = "Mark paths dirty in the dirty-set cache, or list it (Libra extension)",
        after_help = command::dirty::DIRTY_EXAMPLES
    )]
    Dirty(command::dirty::DirtyArgs),
    #[command(
        about = "Manage host-scoped HTTP tokens: login, status, logout (Libra extension)",
        after_help = command::auth::AUTH_EXAMPLES
    )]
    Auth(command::auth::AuthArgs),
    #[command(about = "Log in to Libra website account via browser")]
    Login(command::account::LoginArgs),
    #[command(about = "Show the current Libra website account session")]
    Whoami(command::account::WhoamiArgs),
    #[command(about = "Log out of the Libra website account session")]
    Logout(command::account::LogoutArgs),
    #[command(
        about = "Look up revisions by ordinal on a branch's first-parent chain (Libra extension)",
        after_help = command::revision::REVISION_EXAMPLES
    )]
    Revision(command::revision::RevisionArgs),
    #[command(
        about = "Run a headless local service: notification bus + dirty-mark ingestion (Libra extension)",
        after_help = command::service::SERVICE_EXAMPLES
    )]
    Service(command::service::ServiceArgs),
    #[command(about = "Summarize commit history by author", alias = "slog")]
    Shortlog(command::shortlog::ShortlogArgs),
    #[command(about = "Show various types of objects")]
    Show(command::show::ShowArgs),
    #[command(about = "List references in a local repository")]
    ShowRef(command::show_ref::ShowRefArgs),
    #[command(
        about = "Show branches and their commits",
        after_help = command::show_branch::SHOW_BRANCH_EXAMPLES
    )]
    ShowBranch(command::show_branch::ShowBranchArgs),
    #[command(
        about = "Generate mbox-formatted patch files from commits",
        after_help = command::format_patch::FORMAT_PATCH_EXAMPLES
    )]
    FormatPatch(command::format_patch::FormatPatchArgs),
    #[command(
        about = "Apply plain-text format-patch mail messages",
        after_help = command::am::AM_EXAMPLES
    )]
    Am(command::am::AmArgs),
    #[command(
        about = "Extract metadata, message, and patch from one mail",
        after_help = command::mailinfo::MAILINFO_EXAMPLES
    )]
    Mailinfo(command::mailinfo::MailinfoArgs),
    #[command(
        about = "Iterate over refs in a local repository with formatting and filtering",
        after_help = command::for_each_ref::FOR_EACH_REF_EXAMPLES
    )]
    ForEachRef(command::for_each_ref::ForEachRefArgs),
    #[command(about = "List references in a remote repository")]
    LsRemote(command::ls_remote::LsRemoteArgs),
    #[command(
        about = "List the contents of a tree object",
        after_help = command::ls_tree::LS_TREE_EXAMPLES
    )]
    LsTree(command::ls_tree::LsTreeArgs),
    #[command(about = "Read or update the symbolic HEAD ref")]
    SymbolicRef(command::symbolic_ref::SymbolicRefArgs),
    #[command(
        about = "Print Libra's identity variables",
        after_help = command::var::VAR_EXAMPLES
    )]
    Var(command::var::VarArgs),
    #[command(about = "Parse and normalize revision names and repository paths")]
    RevParse(command::rev_parse::RevParseArgs),
    #[command(about = "List commit objects reachable from a revision")]
    RevList(command::rev_list::RevListArgs),
    #[command(about = "Show changes between commits, commit and working tree, etc")]
    Diff(command::diff::DiffArgs),
    #[command(
        about = "Compare two commit ranges (e.g., two versions of a rebase branch)",
        after_help = command::range_diff::RANGE_DIFF_EXAMPLES
    )]
    RangeDiff(command::range_diff::RangeDiffArgs),
    #[command(about = "Search for patterns in tracked files")]
    Grep(command::grep::GrepArgs),
    #[command(about = "Show author and history of each line of a file")]
    Blame(command::blame::BlameArgs),
    #[command(
        about = "Give an object a human readable name based on an available ref",
        alias = "desc"
    )]
    Describe(command::describe::DescribeArgs),
    #[command(
        about = "Find symbolic names for given revisions",
        after_help = command::name_rev::NAME_REV_EXAMPLES
    )]
    NameRev(command::name_rev::NameRevArgs),
    #[command(
        about = "Add, show, list, or remove notes attached to commits",
        after_help = command::notes::NOTES_EXAMPLES
    )]
    Notes(command::notes::NotesArgs),
    #[command(about = "Provide content, type or size info for repository objects")]
    CatFile(command::cat_file::CatFileArgs),
    #[command(
        about = "Report pathnames excluded by Git/Libra ignore rules",
        after_help = command::check_ignore::CHECK_IGNORE_EXAMPLES
    )]
    CheckIgnore(command::check_ignore::CheckIgnoreArgs),
    #[command(
        about = "Report Git/Libra attributes for pathnames",
        after_help = command::check_attr::CHECK_ATTR_EXAMPLES
    )]
    CheckAttr(command::check_attr::CheckAttrArgs),
    #[command(
        about = "Resolve Name <email> contacts through .mailmap",
        after_help = command::check_mailmap::CHECK_MAILMAP_EXAMPLES
    )]
    CheckMailmap(command::check_mailmap::CheckMailmapArgs),
    #[command(
        about = "Emit history as a fast-import stream (git fast-export)",
        after_help = command::fast_export::FAST_EXPORT_EXAMPLES
    )]
    FastExport(command::fast_export::FastExportArgs),
    #[command(
        about = "Create and inspect Git v2 bundle files",
        after_help = command::bundle::BUNDLE_EXAMPLES
    )]
    Bundle(command::bundle::BundleArgs),
    #[command(
        about = "Import a git fast-import stream",
        after_help = command::fast_import::FAST_IMPORT_EXAMPLES
    )]
    FastImport(command::fast_import::FastImportArgs),
    #[command(
        about = "Generate a shell completion script",
        after_help = command::completions::COMPLETIONS_EXAMPLES
    )]
    Completions(command::completions::CompletionsArgs),
    #[command(about = "Show Libra version and default build options")]
    Version(command::version::VersionArgs),
    #[command(
        about = "Create an archive of files from a named tree",
        after_help = command::archive::ARCHIVE_EXAMPLES
    )]
    Archive(command::archive::ArchiveArgs),
    #[command(about = "Compute Git-compatible object IDs")]
    HashObject(command::hash_object::HashObjectArgs),
    #[command(
        about = "Write the current index out as a tree object",
        after_help = command::write_tree::WRITE_TREE_EXAMPLES
    )]
    WriteTree(command::write_tree::WriteTreeArgs),
    #[command(
        about = "Build a tree-object from ls-tree formatted text (git mktree)",
        after_help = command::mktree::MKTREE_EXAMPLES
    )]
    Mktree(command::mktree::MktreeArgs),
    #[command(
        about = "Create a tag object with extra validation",
        after_help = command::mktag::MKTAG_EXAMPLES
    )]
    Mktag(command::mktag::MktagArgs),
    #[command(
        about = "Create a commit object from an existing tree (plumbing; no ref updates)",
        after_help = command::commit_tree::COMMIT_TREE_EXAMPLES,
        name = "commit-tree"
    )]
    CommitTree(command::commit_tree::CommitTreeArgs),
    #[command(
        about = "Read a tree object into the index",
        after_help = command::read_tree::READ_TREE_EXAMPLES
    )]
    ReadTree(command::read_tree::ReadTreeArgs),
    #[command(
        about = "Copy files from the index to the working tree (git checkout-index)",
        after_help = command::checkout_index::CHECKOUT_INDEX_EXAMPLES
    )]
    CheckoutIndex(command::checkout_index::CheckoutIndexArgs),
    #[command(
        about = "Modify the index directly (add/remove/cacheinfo)",
        after_help = command::update_index::UPDATE_INDEX_EXAMPLES
    )]
    UpdateIndex(command::update_index::UpdateIndexArgs),
    #[command(
        about = "Safely update, create, or delete a refs/heads/<branch> ref",
        after_help = command::update_ref::UPDATE_REF_EXAMPLES
    )]
    UpdateRef(command::update_ref::UpdateRefArgs),
    #[command(
        about = "Check the GPG or SSH signature of commits",
        after_help = command::verify_commit::VERIFY_COMMIT_EXAMPLES
    )]
    VerifyCommit(command::verify_commit::VerifyCommitArgs),
    #[command(about = "Validate pack index files against pack archives")]
    VerifyPack(command::verify_pack::VerifyPackArgs),
    #[command(about = "Count unpacked number of objects and their disk consumption")]
    CountObjects(command::count_objects::CountObjectsArgs),

    #[command(about = "Record changes to the repository", alias = "ci")]
    Commit(command::commit::CommitArgs),
    #[command(about = "List, create, or delete branches", alias = "br")]
    Branch(command::branch::BranchArgs),
    #[command(about = "Switch branches", alias = "sw")]
    Switch(command::switch::SwitchArgs),
    #[command(
        about = "Branch compatibility surface; prefer 'switch' for branches and 'restore' for files"
    )]
    Checkout(command::checkout::CheckoutArgs),
    #[command(about = "Create a new tag")]
    Tag(command::tag::TagArgs),
    #[command(about = "Merge changes")]
    Merge(command::merge::MergeArgs),
    #[command(
        about = "Run a merge-resolution tool for conflicted paths",
        after_help = command::mergetool::MERGETOOL_EXAMPLES
    )]
    Mergetool(command::mergetool::MergetoolArgs),
    #[command(
        about = "Three-way merge files (git merge-file)",
        after_help = command::merge_file::MERGE_FILE_EXAMPLES
    )]
    MergeFile(command::merge_file::MergeFileArgs),
    #[command(
        about = "Perform a merge without touching the index or working tree",
        after_help = command::merge_tree::MERGE_TREE_EXAMPLES
    )]
    MergeTree(command::merge_tree::MergeTreeArgs),
    #[command(
        about = "Find the best common ancestor(s) of two commits",
        after_help = command::merge_base::MERGE_BASE_EXAMPLES
    )]
    MergeBase(command::merge_base::MergeBaseArgs),
    #[command(
        about = "Produce a merge commit message from FETCH_HEAD input",
        after_help = command::fmt_merge_msg::FMT_MERGE_MSG_EXAMPLES
    )]
    FmtMergeMsg(command::fmt_merge_msg::FmtMergeMsgArgs),
    #[command(
        about = "Apply a patch to files and/or to the index (git apply)",
        after_help = command::apply::APPLY_EXAMPLES
    )]
    Apply(command::apply::ApplyArgs),
    #[command(
        about = "Diff between two trees (git diff-tree)",
        after_help = command::diff_plumbing::DIFF_TREE_EXAMPLES
    )]
    DiffTree(command::diff_plumbing::DiffTreeArgs),
    #[command(
        about = "Diff a tree against the working tree (git diff-index)",
        after_help = command::diff_plumbing::DIFF_INDEX_EXAMPLES
    )]
    DiffIndex(command::diff_plumbing::DiffIndexArgs),
    #[command(
        about = "Diff the index against the working tree (git diff-files)",
        after_help = command::diff_plumbing::DIFF_FILES_EXAMPLES
    )]
    DiffFiles(command::diff_plumbing::DiffFilesArgs),
    #[command(
        about = "Compute diff output from pre-computed raw diff pairs (git diff-pairs)",
        after_help = command::diff_pairs::DIFF_PAIRS_EXAMPLES
    )]
    DiffPairs(command::diff_pairs::DiffPairsArgs),
    #[command(
        about = "Vault-backed Git credential helper (fill/store/erase)",
        after_help = command::credential::CREDENTIAL_EXAMPLES
    )]
    Credential(command::credential::CredentialArgs),
    #[command(
        about = "Reuse recorded conflict resolutions (git rerere)",
        after_help = command::rerere::RERERE_EXAMPLES
    )]
    Rerere(command::rerere::RerereArgs),
    #[command(about = "Reapply commits on top of another base tip", alias = "rb")]
    Rebase(command::rebase::RebaseArgs),
    #[command(about = "Reset current HEAD to specified state")]
    Reset(command::reset::ResetArgs),
    #[command(
        about = "Apply the changes introduced by some existing commits",
        alias = "cp"
    )]
    CherryPick(command::cherry_pick::CherryPickArgs),
    #[command(about = "Update remote refs along with associated objects")]
    Push(command::push::PushArgs),
    #[command(about = "Download objects and refs from another repository")]
    Fetch(command::fetch::FetchArgs),
    #[command(about = "Fetch from and integrate with another repository or a local branch")]
    Pull(command::pull::PullArgs),
    #[command(about = "Verify the integrity of objects, refs, and index")]
    Fsck(command::fsck::FsckArgs),
    #[command(
        about = "Clean up repository objects and refs (git gc)",
        after_help = command::gc::GC_EXAMPLES
    )]
    Gc(command::gc::GcArgs),
    #[command(
        about = "Prune unreachable loose objects",
        after_help = command::prune::PRUNE_EXAMPLES
    )]
    Prune(command::prune::PruneArgs),
    #[command(
        about = "Run tasks to optimize Git repository data",
        after_help = command::maintenance::MAINTENANCE_EXAMPLES
    )]
    Maintenance(command::maintenance::MaintenanceArgs),
    #[command(
        about = "Combine repository objects into a single pack",
        after_help = command::repack::REPACK_EXAMPLES
    )]
    Repack(command::repack::RepackArgs),
    #[command(
        about = "Pack heads and tags for efficient repository access",
        after_help = command::pack_refs::PACK_REFS_EXAMPLES
    )]
    PackRefs(command::pack_refs::PackRefsArgs),
    #[command(
        name = "commit-graph",
        about = "Write and verify Git commit-graph files",
        after_help = command::commit_graph::COMMIT_GRAPH_EXAMPLES
    )]
    CommitGraph(command::commit_graph::CommitGraphArgs),
    #[command(about = "Revert some existing commits")]
    Revert(command::revert::RevertArgs),
    #[command(
        about = "Create, list, or delete object replacements (refs/replace)",
        after_help = command::replace::REPLACE_EXAMPLES
    )]
    Replace(command::replace::ReplaceArgs),
    #[command(about = "Manage the log of reference changes (e.g., HEAD, branches)")]
    Reflog(command::reflog::ReflogArgs),
    #[command(about = "View and restore command-level operation history")]
    Op(command::op::OpArgs),
    #[command(
        subcommand,
        about = "Use binary search to find the commit that introduced a bug",
        after_help = command::bisect::BISECT_EXAMPLES
    )]
    Bisect(Bisect),

    #[command(
        subcommand,
        about = "Manage set of tracked repositories",
        after_help = command::remote::REMOTE_EXAMPLES
    )]
    Remote(command::remote::RemoteCmds),
    #[command(about = "Open the repository in the browser")]
    Open(command::open::OpenArgs),
    #[command(about = "Cloud backup and restore operations (D1/R2)")]
    Cloud(command::cloud::CloudArgs),
    #[command(
        about = "Browse a Mega2 remote repository listing (Libra extension)",
        after_help = command::mega2::MEGA2_EXAMPLES
    )]
    Mega2(command::mega2::Mega2Args),

    #[command(about = "Manage AI automation rules and history")]
    Automation(command::automation::AutomationArgs),
    #[command(about = "Inspect AI sandbox diagnostics")]
    Sandbox(command::sandbox::SandboxArgs),
    #[command(
        about = "Manage external-agent capture (Claude Code, Codex, OpenCode, Pi, Hermes, Grok)"
    )]
    Agent(command::agent::AgentArgs),
    #[command(about = "Run read-only external-agent code reviews (AG-22)")]
    Review(command::agent::review::ReviewArgs),
    #[command(about = "Run read-only round-robin agent investigations (AG-23)")]
    Investigate(command::agent::investigate::InvestigateArgs),
    #[command(
        about = "Build pack index file for an existing packed archive",
        hide = true
    )]
    IndexPack(command::index_pack::IndexPackArgs),
    #[command(
        about = "Create a pack from object ids read on stdin (internal plumbing)",
        after_help = command::pack_objects::PACK_OBJECTS_EXAMPLES,
        hide = true
    )]
    PackObjects(command::pack_objects::PackObjectsArgs),
    #[command(
        about = "Write and manage multi-pack index files (internal plumbing)",
        after_help = command::multi_pack_index::MULTI_PACK_INDEX_EXAMPLES,
        hide = true
    )]
    MultiPackIndex(command::multi_pack_index::MultiPackIndexArgs),
    #[command(
        about = "Receive what is pushed into the repository (internal plumbing)",
        hide = true
    )]
    ReceivePack(command::receive_pack::ReceivePackArgs),
    #[command(
        about = "Send objects packed back to fetch-pack (internal plumbing)",
        hide = true
    )]
    UploadPack(command::upload_pack::UploadPackArgs),
    #[command(
        about = "Compatibility entry for hook configurations installed by `libra agent enable`",
        hide = true
    )]
    Hooks(command::hooks::HooksArgs),
}

#[derive(Subcommand, Debug)]
pub enum Stash {
    #[command(about = "Save your local modifications to a new stash")]
    Push {
        #[arg(short, long, help = "The message to display for the stash")]
        message: Option<String>,
        #[arg(
            short = 'u',
            long = "include-untracked",
            help = "Include untracked files in the stash",
            overrides_with = "no_include_untracked"
        )]
        include_untracked: bool,
        #[arg(
            long = "no-include-untracked",
            help = "Do not include untracked files (the default); countermands an earlier -u/--include-untracked (last one wins)",
            overrides_with = "include_untracked"
        )]
        no_include_untracked: bool,
        #[arg(
            short = 'a',
            long = "all",
            help = "Include untracked and ignored files in the stash"
        )]
        all: bool,
        #[arg(
            short = 'k',
            long = "keep-index",
            help = "Keep staged changes in the index and working tree"
        )]
        keep_index: bool,
        #[arg(
            value_name = "pathspec",
            help = "Stash only the changes to the given paths, leaving the rest of the working tree intact"
        )]
        pathspec: Vec<String>,
    },
    #[command(about = "Remove a single stashed state from the stash list")]
    Pop {
        #[arg(help = "The stash to pop")]
        stash: Option<String>,
        #[arg(
            long = "index",
            help = "Reinstate the stashed index as well as the working tree"
        )]
        index: bool,
    },
    #[command(about = "List the stashes that you currently have")]
    List,
    #[command(about = "Like pop, but do not remove the state from the stash list")]
    Apply {
        #[arg(help = "The stash to apply")]
        stash: Option<String>,
        #[arg(
            long = "index",
            help = "Reinstate the stashed index as well as the working tree"
        )]
        index: bool,
    },
    #[command(about = "Remove a single stashed state from the stash list")]
    Drop {
        #[arg(help = "The stash to drop")]
        stash: Option<String>,
    },
    #[command(
        about = "Show the changes recorded in the stash as a file-level summary or a unified diff (-p)"
    )]
    Show {
        #[arg(help = "Stash reference (default: stash@{0})")]
        stash: Option<String>,
        #[arg(long, help = "Show only the file names that changed")]
        name_only: bool,
        #[arg(long, help = "Show only file names with their status code")]
        name_status: bool,
        #[arg(
            short = 'p',
            long = "patch",
            help = "Show the stashed changes as a unified diff (patch)"
        )]
        patch: bool,
    },
    #[command(about = "Create and check out a new branch from the stash, then drop it")]
    Branch {
        #[arg(help = "Name of the new branch to create")]
        branch: String,
        #[arg(help = "Stash reference (default: stash@{0})")]
        stash: Option<String>,
    },
    #[command(about = "Remove all stashed entries")]
    Clear {
        #[arg(
            long,
            help = "Skip confirmation; required outside JSON / machine modes"
        )]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum Bisect {
    #[command(about = "Start a new bisect session")]
    Start {
        #[arg(help = "Bad commit to start from")]
        bad: Option<String>,
        #[arg(help = "Good commits to start from (positional)", value_name = "GOOD")]
        good: Vec<String>,
        #[arg(
            long = "good",
            short,
            value_name = "GOOD",
            help = "Good commit to mark (compatibility alias for the first positional good)"
        )]
        good_opt: Option<String>,
        #[arg(
            long = "first-parent",
            help = "Follow only the first parent of merge commits while bisecting"
        )]
        first_parent: bool,
        #[arg(
            long = "term-old",
            visible_alias = "term-good",
            value_name = "TERM",
            help = "Custom term for the old/good state (repeatable; last one wins)"
        )]
        term_old: Vec<String>,
        #[arg(
            long = "term-new",
            visible_alias = "term-bad",
            value_name = "TERM",
            help = "Custom term for the new/bad state (repeatable; last one wins)"
        )]
        term_new: Vec<String>,
    },
    #[command(about = "Mark the current or given commit as bad")]
    Bad {
        #[arg(help = "Commit to mark as bad")]
        rev: Option<String>,
    },
    #[command(about = "Mark the current or given commit as good")]
    Good {
        #[arg(help = "Commit to mark as good")]
        rev: Option<String>,
    },
    #[command(about = "End bisect session and restore original HEAD")]
    Reset {
        #[arg(help = "Commit to reset to (optional)")]
        rev: Option<String>,
    },
    #[command(about = "Skip current commit and move to next")]
    Skip {
        #[arg(help = "Commit to skip")]
        rev: Option<String>,
    },
    #[command(about = "Show bisect log")]
    Log,
    #[command(about = "Run a script for each commit until convergence")]
    Run {
        #[arg(
            help = "Command to run for each commit; first arg is the executable",
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        cmd: Vec<String>,
    },
    #[command(
        about = "Show the current bisect state and remaining candidates",
        visible_alias = "visualize"
    )]
    View {
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARG",
            help = "Optional git-log display options and pathspecs (e.g. -p -- <path>)"
        )]
        args: Vec<String>,
    },
    #[command(about = "Show the current bisect terms")]
    Terms {
        #[arg(
            long = "term-good",
            visible_alias = "term-old",
            conflicts_with = "term_bad",
            help = "Print only the old/good term"
        )]
        term_good: bool,
        #[arg(
            long = "term-bad",
            visible_alias = "term-new",
            conflicts_with = "term_good",
            help = "Print only the new/bad term"
        )]
        term_bad: bool,
    },
    #[command(
        about = "Custom bisect term mark (e.g. 'fast'/'slow' from --term-old/--term-new)",
        external_subcommand
    )]
    Term(Vec<String>),
}

/// Synchronous CLI entry — used by both the `libra` binary and embedders that cannot
/// (or do not wish to) own their own Tokio runtime.
///
/// Functional scope:
/// - Builds a multi-thread Tokio runtime, then drives [`parse_async`] to completion.
/// - When `args` is `None`, the underlying parser falls back to `std::env::args`.
///
/// Boundary conditions:
/// - Calling this from inside an existing Tokio runtime panics; embedders that are
///   already async must call [`parse_async`] directly. See the embedding contract in
///   [`crate::exec`].
/// - Returns `CliError::fatal` if the runtime itself cannot be constructed (extremely
///   unlikely outside of OOM scenarios).
pub fn parse(args: Option<&[&str]>) -> CliResult<()> {
    command::ensure_lazy_fetch_port_registered();
    let argv: Vec<std::ffi::OsString> = match args {
        Some(args) => args.iter().map(std::ffi::OsString::from).collect(),
        None => env::args_os().collect(),
    };
    let mut runtime_builder = tokio::runtime::Builder::new_multi_thread();
    runtime_builder.enable_all();
    if crate::internal::ai::mcp_server::exec::is_read_worker_argv(&argv) {
        // The private worker serves one read under an address-space ceiling.
        // A host-sized runtime can exhaust that ceiling before SQLx starts
        // its SQLite thread. Explicit sizing also overrides the inherited
        // TOKIO_WORKER_THREADS value; ordinary CLI/server sizing is unchanged.
        runtime_builder.worker_threads(2);
    } else if env::var_os("TOKIO_WORKER_THREADS").is_none()
        && argv.get(1).is_some_and(|arg| {
            arg == "hooks" || arg == crate::internal::ai::capture::spool::DRAIN_ARG
        })
    {
        // One short callback or one serialized queue writer per process.
        // Avoid starting a host-sized pool for each concurrent publisher.
        runtime_builder.worker_threads(2);
    }
    let runtime = runtime_builder
        .build()
        .map_err(|e| CliError::fatal(format!("failed to create tokio runtime: {e}")))?;

    // The one vetted telemetry span (lore.md 1.7): canonical subcommand name,
    // duration, and on failure the stable LBR-* code — NOTHING else. Plain
    // `tracing`, so it is a no-op without a matching layer; the OTLP layer is
    // feature+endpoint gated, and the fmt layer excludes this target so
    // LIBRA_LOG output is byte-unchanged. Library embedders calling
    // parse_async/exec_async directly bypass it (documented).
    // Resolve the telemetry name lazily only when this span is enabled.
    let span = tracing::info_span!(
        target: "libra::telemetry",
        "libra.command",
        libra.command = canonical_command_name(args).as_deref().unwrap_or("<none>"),
        otel.status_code = tracing::field::Empty,
        libra.error_code = tracing::field::Empty,
    );
    let result = span.in_scope(|| {
        #[cfg(debug_assertions)]
        if let Some(hook_result) = maybe_run_cli_override_lifecycle_hook(&runtime, args) {
            return hook_result;
        }
        runtime.block_on(Box::pin(parse_async(args)))
    });
    if let Err(error) = &result {
        // tracing-opentelemetry maps `otel.status_code` to the OTel status.
        span.record("otel.status_code", "ERROR");
        span.record("libra.error_code", error.stable_code().as_str());
    }
    result
}

#[cfg(debug_assertions)]
enum CliOverrideLifecycleHook {
    PanicInScope,
    CancelAndSubsequentRead,
    DetachedRevoke,
    WorkerJoin,
    CopiedCancel,
    CopiedNoWriteNoOutput,
}

#[cfg(debug_assertions)]
fn active_cli_override_lifecycle_hook() -> Option<CliOverrideLifecycleHook> {
    if std::env::var("LIBRA_TEST").ok().as_deref() != Some("1") {
        return None;
    }
    match std::env::var("LIBRA_TEST_CLI_OVERRIDE_HOOK")
        .ok()
        .as_deref()
    {
        Some("panic_in_scope") => Some(CliOverrideLifecycleHook::PanicInScope),
        Some("cancel_and_subsequent_read") => {
            Some(CliOverrideLifecycleHook::CancelAndSubsequentRead)
        }
        Some("detached_revoke") => Some(CliOverrideLifecycleHook::DetachedRevoke),
        Some("worker_join") => Some(CliOverrideLifecycleHook::WorkerJoin),
        Some("copied_cancel") => Some(CliOverrideLifecycleHook::CopiedCancel),
        Some("copied_no_write_no_output") => Some(CliOverrideLifecycleHook::CopiedNoWriteNoOutput),
        _ => None,
    }
}

#[cfg(debug_assertions)]
struct CliOverrideHookControl {
    ready_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<String>>>,
    worker_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<HookWorkerHandle>>>,
}

#[cfg(debug_assertions)]
struct HookWorkerOutcome {
    observed_before: Option<String>,
    observed_after: Option<String>,
    post_revoke_ran: bool,
}

#[cfg(debug_assertions)]
type HookWorkerHandle = tokio::task::JoinHandle<HookWorkerOutcome>;

#[cfg(debug_assertions)]
static CLI_OVERRIDE_HOOK_CONTROL: std::sync::Mutex<Option<std::sync::Arc<CliOverrideHookControl>>> =
    std::sync::Mutex::new(None);

#[cfg(debug_assertions)]
fn maybe_run_cli_override_lifecycle_hook(
    runtime: &tokio::runtime::Runtime,
    args: Option<&[&str]>,
) -> Option<CliResult<()>> {
    let hook = active_cli_override_lifecycle_hook()?;
    if matches!(hook, CliOverrideLifecycleHook::PanicInScope) {
        return None;
    }
    let owned_args: Option<Vec<String>> =
        args.map(|slice| slice.iter().map(|s| (*s).to_string()).collect());
    Some(runtime.block_on(async move {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async move {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<String>();
        let (worker_tx, worker_rx) = tokio::sync::oneshot::channel::<HookWorkerHandle>();
        let control = std::sync::Arc::new(CliOverrideHookControl {
            ready_tx: std::sync::Mutex::new(Some(ready_tx)),
            worker_tx: std::sync::Mutex::new(Some(worker_tx)),
        });
        if let Ok(mut slot) = CLI_OVERRIDE_HOOK_CONTROL.lock() {
            *slot = Some(std::sync::Arc::clone(&control));
        }

        let invocation_handle = tokio::task::spawn_local(async move {
            match owned_args {
                Some(ref vec) => {
                    let refs: Vec<&str> = vec.iter().map(String::as_str).collect();
                    parse_async(Some(&refs)).await
                }
                None => parse_async(None).await,
            }
        });

        let ready_value = tokio::time::timeout(std::time::Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| CliError::fatal("lifecycle hook timed out waiting for active scope"))?
            .map_err(|_| CliError::fatal("lifecycle hook readiness channel dropped early"))?;

        let result: CliResult<()> = match hook {
            CliOverrideLifecycleHook::CancelAndSubsequentRead => {
                invocation_handle.abort();
                match invocation_handle.await {
                    Err(join_err) if join_err.is_cancelled() => {}
                    other => {
                        return Err(CliError::fatal(format!(
                            "expected cancelled invocation future, got: {other:?}"
                        )));
                    }
                }
                if crate::internal::config::current_cli_config_overrides().is_some() {
                    return Err(CliError::fatal(
                        "current_cli_config_overrides remained bound after cancellation",
                    ));
                }
                let after_strict = crate::internal::config::read_cascaded_config_value_strict(
                    crate::internal::config::LocalIdentityTarget::CurrentRepo,
                    "status.branch",
                )
                .await
                .map_err(|e| CliError::fatal(format!("strict read after cancel failed: {e}")))?;
                if after_strict.is_some() {
                    return Err(CliError::fatal(format!(
                        "cancelled override leaked into strict read: {after_strict:?}"
                    )));
                }
                // Clear hook before running the subsequent real CLI invocation in the same process.
                if let Ok(mut slot) = CLI_OVERRIDE_HOOK_CONTROL.lock() {
                    *slot = None;
                }
                // Run subsequent invocation without `-c` inside the same subprocess.
                parse_async(Some(&["libra", "status", "--short"])).await?;
                eprintln!(
                    "cfg13_cancel_revoke:ok active={ready_value} cancelled=true after_strict=none"
                );
                Ok(())
            }
            CliOverrideLifecycleHook::DetachedRevoke | CliOverrideLifecycleHook::WorkerJoin => {
                let worker_handle =
                    tokio::time::timeout(std::time::Duration::from_secs(5), worker_rx)
                        .await
                        .map_err(|_| CliError::fatal("timed out waiting for worker handle"))?
                        .map_err(|_| CliError::fatal("worker handle channel dropped"))?;
                let inv_res =
                    tokio::time::timeout(std::time::Duration::from_secs(5), invocation_handle)
                        .await
                        .map_err(|_| CliError::fatal("timed out waiting for invocation"))?
                        .map_err(|e| CliError::fatal(format!("invocation join failed: {e}")))?;
                inv_res?;
                let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), worker_handle)
                    .await
                    .map_err(|_| CliError::fatal("timed out waiting for worker controlled exit"))?
                    .map_err(|e| CliError::fatal(format!("worker join failed: {e}")))?;
                if outcome.observed_before.is_none() {
                    return Err(CliError::fatal(
                        "worker did not observe active override before revocation",
                    ));
                }
                if outcome.observed_after.is_some() {
                    return Err(CliError::fatal(
                        "worker still observed override after lease revocation",
                    ));
                }
                if outcome.post_revoke_ran {
                    return Err(CliError::fatal(
                        "worker executed guarded side effect after lease revocation",
                    ));
                }
                let probe_key = if matches!(hook, CliOverrideLifecycleHook::DetachedRevoke) {
                    "custom.worker20"
                } else {
                    "custom.join20"
                };
                let subsequent = crate::internal::config::read_cascaded_config_value_strict(
                    crate::internal::config::LocalIdentityTarget::CurrentRepo,
                    probe_key,
                )
                .await
                .map_err(|e| CliError::fatal(format!("post-join read failed: {e}")))?;
                if subsequent.is_some() {
                    return Err(CliError::fatal(
                        "override persisted or leaked after worker join",
                    ));
                }
                eprintln!(
                    "cfg20_worker:ok joined=true after_revoke=none post_revoke_ran=false subsequent=none"
                );
                Ok(())
            }
            CliOverrideLifecycleHook::CopiedCancel
            | CliOverrideLifecycleHook::CopiedNoWriteNoOutput => {
                let worker_handle =
                    tokio::time::timeout(std::time::Duration::from_secs(5), worker_rx)
                        .await
                        .map_err(|_| CliError::fatal("timed out waiting for copied worker handle"))?
                        .map_err(|_| CliError::fatal("copied worker handle channel dropped"))?;
                invocation_handle.abort();
                match invocation_handle.await {
                    Err(join_err) if join_err.is_cancelled() => {}
                    other => {
                        return Err(CliError::fatal(format!(
                            "expected cancelled invocation future, got: {other:?}"
                        )));
                    }
                }
                let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), worker_handle)
                    .await
                    .map_err(|_| CliError::fatal("timed out waiting for copied worker exit"))?
                    .map_err(|e| CliError::fatal(format!("copied worker join failed: {e}")))?;
                if outcome.observed_before.is_none() {
                    return Err(CliError::fatal(
                        "copied worker did not materialize override before cancellation",
                    ));
                }
                if outcome.observed_after.is_some() {
                    return Err(CliError::fatal(
                        "copied worker observed override after cancellation",
                    ));
                }
                if outcome.post_revoke_ran {
                    return Err(CliError::fatal(
                        "copied worker executed side effect after cancellation",
                    ));
                }
                let probe_key = if matches!(hook, CliOverrideLifecycleHook::CopiedCancel) {
                    "custom.copied34"
                } else {
                    "custom.copied34out"
                };
                let subsequent = crate::internal::config::read_cascaded_config_value_strict(
                    crate::internal::config::LocalIdentityTarget::CurrentRepo,
                    probe_key,
                )
                .await
                .map_err(|e| CliError::fatal(format!("post-cancel read failed: {e}")))?;
                if subsequent.is_some() {
                    return Err(CliError::fatal(
                        "copied override leaked into subsequent strict read",
                    ));
                }
                eprintln!(
                    "cfg34_copied:ok joined=true after_revoke=none post_revoke_ran=false subsequent=none"
                );
                Ok(())
            }
            CliOverrideLifecycleHook::PanicInScope => Ok(()),
        };

        if let Ok(mut slot) = CLI_OVERRIDE_HOOK_CONTROL.lock() {
            *slot = None;
        }
        result
            })
            .await
    }))
}

/// The CANONICAL subcommand name for telemetry: the raw argv token resolved
/// through clap's own metadata (aliases like `br` canonicalize to `branch`).
/// Never derived from user argv content beyond the subcommand token itself.
fn canonical_command_name_from_argv(
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> Option<String> {
    let (index, after_double_dash) = find_subcommand_with_root(argv, root_cmd)?;
    if after_double_dash {
        return None;
    }
    let token = argv.get(index)?.to_str()?;
    root_cmd
        .get_subcommands()
        .find(|candidate| {
            candidate.get_name() == token || candidate.get_all_aliases().any(|alias| alias == token)
        })
        .map(|candidate| candidate.get_name().to_string())
}

fn canonical_command_name(args: Option<&[&str]>) -> Option<String> {
    let argv: Vec<std::ffi::OsString> = match args {
        Some(args) => args.iter().map(std::ffi::OsString::from).collect(),
        None => env::args_os().collect(),
    };
    let cli = <Cli as clap::CommandFactory>::command();
    canonical_command_name_from_argv(&argv, &cli)
}

/// Rewrite Git-style `-<n>` shortcuts into the long-form `-n <n>` flag, but only when
/// the active subcommand is `log`.
///
/// Git accepts `git log -3` as shorthand for `git log -n 3`, but clap cannot express a
/// purely numeric flag without conflicting with positional revisions. This helper
/// patches argv before clap sees it so users keep the familiar shortcut.
///
/// Boundary conditions:
/// - The rewrite only fires for arguments before any `--` separator inside the `log`
///   subcommand, so paths or revisions that happen to look like `-3` are preserved
///   verbatim once the user explicitly closes the option list.
/// - When `log` is not the active subcommand the original argv is returned unchanged,
///   leaving every other command's `-<n>` semantics untouched.
///
/// See: [`tests::clap_alias_br_resolves_to_branch`] and friends for related parser
/// behaviour. The exact rewrite is exercised end-to-end by the integration tests in
/// `tests/command/log_test.rs`.
/// Rewrite Git's attached `-M<n>`/`-M<n>%` shorthand into the long
/// `--find-renames=<n>` form before clap sees it. A bare `-M` is untouched so it
/// never swallows the revision argument.
fn rewrite_format_patch_rename_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((command_index, _)) = find_subcommand_index(&args) else {
        return args;
    };
    if !matches!(args.get(command_index), Some(name) if name == "format-patch") {
        return args;
    }
    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len());
    out.extend(args.iter().take(command_index + 1).cloned());
    let mut after_double_dash = false;
    for arg in args.into_iter().skip(command_index + 1) {
        if after_double_dash {
            out.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            out.push(arg);
            continue;
        }
        let text = arg.to_string_lossy().to_string();
        if let Some(rest) = text.strip_prefix("-M")
            && !rest.is_empty()
            && !rest.starts_with('-')
        {
            out.push(std::ffi::OsString::from(format!("--find-renames={rest}")));
            continue;
        }
        out.push(arg);
    }
    out
}

fn rewrite_short_number_args(
    args: Vec<std::ffi::OsString>,
    command: &str,
) -> Vec<std::ffi::OsString> {
    rewrite_short_number_args_to(args, command, "-n")
}

/// Rewrite Git's `-<n>` numeric shorthand (`log -3`, `format-patch -3`) into
/// `<target_flag> <n>`. `log`/`reflog` consume it as `-n <n>`; `format-patch`
/// uses its own hidden `--last-n`.
fn rewrite_short_number_args_to(
    args: Vec<std::ffi::OsString>,
    command: &str,
    target_flag: &'static str,
) -> Vec<std::ffi::OsString> {
    // Detect the real subcommand position to avoid rewriting positional args for other commands.
    let subcommand = find_subcommand_index(&args);
    let Some((log_index, from_double_dash)) = subcommand else {
        return args;
    };
    if !matches!(args.get(log_index), Some(name) if name == command) {
        return args;
    }

    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len() + 2);
    if from_double_dash {
        // Drop the `--` that was used to separate global args from the subcommand.
        for (idx, arg) in args.iter().enumerate().take(log_index + 1) {
            if idx + 1 == log_index && arg == "--" {
                continue;
            }
            out.push(arg.clone());
        }
    } else {
        out.extend(args.iter().take(log_index + 1).cloned());
    }

    // Respect `--` inside the log subcommand: stop rewriting after it.
    let mut after_double_dash = false;
    for arg in args.into_iter().skip(log_index + 1) {
        if after_double_dash {
            out.push(arg);
            continue;
        }

        if arg == "--" {
            after_double_dash = true;
            out.push(arg);
            continue;
        }

        // A non-UTF-8 argument is never one of these ASCII shortcuts, so it
        // passes through untouched rather than being lossily inspected.
        match arg.to_str() {
            Some(text) if is_short_number_flag(text) => {
                out.push(std::ffi::OsString::from(target_flag));
                out.push(std::ffi::OsString::from(&text[1..]));
            }
            _ => out.push(arg),
        }
    }

    out
}

/// Rewrite Git's `rev-list -<digit>...` count shorthand (`-1`, `-0`, `-1q`)
/// into `--max-count=<tail>` (RL-01 / ADR-RL-03), only before `--` and never
/// when the token is a separated option value (including short-option clusters
/// like `-in -1` where `-n` consumes `-1`).
fn rewrite_rev_list_count_args(
    args: Vec<std::ffi::OsString>,
    root_cmd: &clap::Command,
) -> Vec<std::ffi::OsString> {
    let subcommand = find_subcommand_index(&args);
    let Some((rev_list_index, from_double_dash)) = subcommand else {
        return args;
    };
    if !matches!(args.get(rev_list_index), Some(name) if name == "rev-list") {
        return args;
    }

    let mut built = root_cmd.clone();
    built.build();
    let Some(rev_list_cmd) = built.find_subcommand("rev-list") else {
        return args;
    };

    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len());
    if from_double_dash {
        for (idx, arg) in args.iter().enumerate().take(rev_list_index + 1) {
            if idx + 1 == rev_list_index && arg == "--" {
                continue;
            }
            out.push(arg.clone());
        }
    } else {
        out.extend(args.iter().take(rev_list_index + 1).cloned());
    }

    let mut idx = rev_list_index + 1;
    while idx < args.len() {
        if args[idx] == "--" || args[idx] == "--end-of-options" {
            out.extend(args[idx..].iter().cloned());
            break;
        }
        let span = command::rev_list_input::option_value_span(&args, idx, rev_list_cmd);
        if span >= 2 {
            out.push(args[idx].clone());
            out.push(args[idx + 1].clone());
            idx += 2;
            continue;
        }
        if span == 1 {
            out.push(args[idx].clone());
            idx += 1;
            continue;
        }
        if let Some(text) = args[idx].to_str()
            && text.starts_with('-')
            && text.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        {
            out.push(std::ffi::OsString::from(format!(
                "--max-count={}",
                &text[1..]
            )));
        } else {
            out.push(args[idx].clone());
        }
        idx += 1;
    }

    out
}

fn rewrite_index_pack_progress_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let subcommand = find_subcommand_index(&args);
    let Some((index_pack_index, from_double_dash)) = subcommand else {
        return args;
    };
    if !matches!(args.get(index_pack_index), Some(name) if name == "index-pack") {
        return args;
    }

    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len());
    if from_double_dash {
        for (idx, arg) in args.iter().enumerate().take(index_pack_index + 1) {
            if idx + 1 == index_pack_index && arg == "--" {
                continue;
            }
            out.push(arg.clone());
        }
    } else {
        out.extend(args.iter().take(index_pack_index + 1).cloned());
    }

    let mut after_double_dash = false;
    for arg in args.into_iter().skip(index_pack_index + 1) {
        if after_double_dash {
            out.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            out.push(arg);
            continue;
        }
        match arg.to_str() {
            Some("--progress") => out.push(std::ffi::OsString::from("--progress=text")),
            Some("--no-progress") => out.push(std::ffi::OsString::from("--progress=none")),
            _ => out.push(arg),
        }
    }

    out
}

/// Rewrite Git-style boolean `fsck`/`prune --progress` and `--no-progress`
/// flags into global `--progress=<MODE>`.
///
/// Multiple boolean flags after the subcommand (before `--`) resolve
/// last-one-wins and override any root-level `--progress`. Tokens after `--`
/// are left untouched.
fn rewrite_boolean_progress_args(
    args: Vec<std::ffi::OsString>,
) -> CliResult<Vec<std::ffi::OsString>> {
    let Some((command_index, from_double_dash)) = find_subcommand_index(&args) else {
        return Ok(args);
    };
    let Some(command_name @ ("fsck" | "prune")) =
        args.get(command_index).and_then(|name| name.to_str())
    else {
        return Ok(args);
    };

    let mut last_bool_mode: Option<&'static str> = None;
    let mut after_double_dash = false;
    let mut tail: Vec<std::ffi::OsString> =
        Vec::with_capacity(args.len().saturating_sub(command_index));
    for arg in args.iter().skip(command_index + 1) {
        if after_double_dash {
            tail.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            tail.push(arg.clone());
            continue;
        }
        match arg.to_str() {
            Some("--progress") => {
                last_bool_mode = Some("text");
            }
            Some("--no-progress") => {
                last_bool_mode = Some("none");
            }
            Some(s) if s.starts_with("--progress=") || s.starts_with("--no-progress=") => {
                return Err(CliError::command_usage(format!(
                    "option '--progress' for '{command_name}' is a boolean flag and does not take a value; use '--progress' or '--no-progress' (or pass global '--progress=<MODE>' before '{command_name}')",
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments));
            }
            _ => tail.push(arg.clone()),
        }
    }

    let root_cmd = <Cli as clap::CommandFactory>::command();
    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len() + 1);
    let mut skip_next_root_progress_value = false;
    let mut preserve_next_root_option_value = false;
    for (idx, arg) in args.iter().enumerate().take(command_index + 1) {
        if from_double_dash && idx + 1 == command_index && arg == "--" {
            continue;
        }
        if idx > 0 && idx < command_index {
            if preserve_next_root_option_value {
                preserve_next_root_option_value = false;
                out.push(arg.clone());
                continue;
            }
            if last_bool_mode.is_some() {
                if skip_next_root_progress_value {
                    skip_next_root_progress_value = false;
                    continue;
                }
                if arg == "--progress" {
                    skip_next_root_progress_value = true;
                    continue;
                }
                if arg.to_str().is_some_and(|s| s.starts_with("--progress=")) {
                    continue;
                }
            }
            if arg.to_str().is_some_and(|tok| {
                tok != "--progress" && root_option_takes_separate_value(&root_cmd, tok)
            }) {
                preserve_next_root_option_value = true;
            }
        }
        out.push(arg.clone());
    }
    if let Some(mode) = last_bool_mode {
        out.push(std::ffi::OsString::from(format!("--progress={mode}")));
    }
    out.extend(tail);
    Ok(out)
}

/// Rewrite Git-style boolean `push --progress` into the hidden local flag
/// `--force-progress` before clap parses global `--progress <MODE>` (ADR-PS-04).
///
/// Only acts when the subcommand is `push`. Scans tokens after `push` and
/// before `--`: an exact `--progress` whose following token is one of the
/// global mode words (`json`/`text`/`none`/`auto`) is left untouched; any other
/// bare `--progress` becomes `--force-progress`. `--progress=<MODE>` and tokens
/// before `push` are never rewritten.
fn rewrite_push_progress_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((push_index, from_double_dash)) = find_subcommand_index(&args) else {
        return args;
    };
    if from_double_dash || !matches!(args.get(push_index), Some(name) if name == "push") {
        return args;
    }

    let mut out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len());
    out.extend(args.iter().take(push_index + 1).cloned());

    let mut after_double_dash = false;
    let rest = &args[push_index + 1..];
    for (offset, arg) in rest.iter().enumerate() {
        if after_double_dash {
            out.push(arg.clone());
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            out.push(arg.clone());
            continue;
        }
        if arg.to_str() == Some("--progress") {
            let next_is_mode = rest
                .get(offset + 1)
                .and_then(|next| next.to_str())
                .is_some_and(|next| matches!(next, "json" | "text" | "none" | "auto"));
            if next_is_mode {
                out.push(arg.clone());
            } else {
                out.push(std::ffi::OsString::from("--force-progress"));
            }
            continue;
        }
        out.push(arg.clone());
    }

    out
}

/// Rewrite a bare `clone --progress` into `--progress=text` before clap sees it.
///
/// Git's `clone --progress` is a boolean flag, but Libra's global `--progress`
/// option takes a mode value; without this rewrite clap consumes the clone URL
/// as the mode. A bare `--progress` followed by an explicit mode token keeps
/// the legacy `--progress <mode>` spelling; any other following token is a
/// positional, so the bare flag becomes `--progress=text` without consuming it.
/// `--no-progress` is deliberately left for clone's own handler.
fn rewrite_clone_progress_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((clone_index, from_double_dash)) = find_subcommand_index(&args) else {
        return args;
    };
    if from_double_dash || !matches!(args.get(clone_index), Some(name) if name == "clone") {
        return args;
    }

    let root_cmd = <Cli as clap::CommandFactory>::command();
    let mut out: Vec<std::ffi::OsString> = args.iter().take(clone_index + 1).cloned().collect();
    // A bare global `--progress` in the prefix is boolean for clone, even when
    // another global flag sits between it and the subcommand. An explicit
    // `--progress <mode>` prefix is left untouched. Operands consumed by other
    // separate-value root flags (such as `-c <key>=<value>`) are never rewritten.
    let mut index = 1;
    while index < clone_index {
        if out[index] == "--progress" {
            let next_is_mode = out
                .get(index + 1)
                .and_then(|next| next.to_str())
                .is_some_and(|next| matches!(next, "json" | "text" | "none" | "auto"));
            if !next_is_mode {
                out[index] = std::ffi::OsString::from("--progress=text");
                index += 1;
            } else {
                index += 2;
            }
            continue;
        }
        if out[index]
            .to_str()
            .is_some_and(|tok| root_option_takes_separate_value(&root_cmd, tok))
        {
            index = (index + 2).min(clone_index);
            continue;
        }
        index += 1;
    }

    let mut after_double_dash = false;
    let mut rest = args.into_iter().skip(clone_index + 1).peekable();
    while let Some(arg) = rest.next() {
        if after_double_dash {
            out.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            out.push(arg);
            continue;
        }
        if arg == "--progress" {
            let explicit_mode = rest
                .peek()
                .and_then(|next| next.to_str())
                .map(str::to_owned)
                .filter(|next| matches!(next.as_str(), "json" | "text" | "none" | "auto"));
            if let Some(mode) = explicit_mode {
                out.push(std::ffi::OsString::from(format!("--progress={mode}")));
                rest.next();
            } else {
                out.push(std::ffi::OsString::from("--progress=text"));
            }
        } else {
            out.push(arg);
        }
    }
    out
}

/// Rewrite `libra pull` short `-r<value>` options and `-q`/`-v` verbosity order
/// before clap parses `Cli` (issues/532 ADR-PL-03 / PL-04, ADR-PL-06 / PL-07).
///
/// Only acts when the resolved subcommand is `pull` (never touches other
/// subcommands or tokens after `--`):
/// - Short `-r` follows Git's `PARSE_OPT_OPTARG` rule: `-r` alone becomes
///   `--rebase`, and `-r<rest>` (including `-rtrue`, `-ri`, `-rv`) becomes
///   `--rebase=<rest>`.
/// - Short bundles whose characters before `r` (or in full when no `r` is
///   present) are strictly `q`/`v` (e.g. `-qv`, `-vq`, `-vv`, `-qri`) fold
///   their `q`/`v` flags into Git's `OPT__VERBOSITY` counter in argv order and
///   rewrite any trailing `r...` in place.
/// - Root-level `-q`/`--quiet` before `pull` and post-`pull` `-q`/`--quiet`/
///   `-v`/`--verbose` (before `--`) are folded using Git's rule (`-v` resets a
///   negative verbosity to `1` else increments; `-q` resets a positive
///   verbosity to `-1` else decrements), stripped from their original
///   positions, and when the final verbosity is non-zero a single `--quiet` or
///   `--verbose` is inserted immediately after `pull`.
fn rewrite_pull_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((pull_index, from_double_dash)) = find_subcommand_index(&args) else {
        return args;
    };
    if from_double_dash || !matches!(args.get(pull_index), Some(name) if name == "pull") {
        return args;
    }

    let root_cmd = <Cli as clap::CommandFactory>::command();
    let mut verbosity: i32 = 0;
    let apply_quiet = |v: &mut i32| {
        if *v > 0 {
            *v = -1;
        } else {
            *v -= 1;
        }
    };
    let apply_verbose = |v: &mut i32| {
        if *v < 0 {
            *v = 1;
        } else {
            *v += 1;
        }
    };

    let mut prefix_out: Vec<std::ffi::OsString> = Vec::with_capacity(pull_index + 2);
    if let Some(first) = args.first() {
        prefix_out.push(first.clone());
    }
    let mut index = 1usize;
    while index < pull_index {
        let tok = &args[index];
        if tok == "-q" || tok == "--quiet" {
            apply_quiet(&mut verbosity);
            index += 1;
            continue;
        }
        prefix_out.push(tok.clone());
        if tok
            .to_str()
            .is_some_and(|s| root_option_takes_separate_value(&root_cmd, s))
            && index + 1 < pull_index
        {
            prefix_out.push(args[index + 1].clone());
            index += 2;
            continue;
        }
        index += 1;
    }
    // Keep the `pull` subcommand token itself.
    prefix_out.push(args[pull_index].clone());

    let mut post_out: Vec<std::ffi::OsString> = Vec::with_capacity(args.len() - pull_index);
    let mut after_double_dash = false;
    let rest = &args[pull_index + 1..];
    let mut offset = 0usize;
    while offset < rest.len() {
        let arg = &rest[offset];
        if after_double_dash {
            post_out.push(arg.clone());
            offset += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            post_out.push(arg.clone());
            offset += 1;
            continue;
        }
        if matches!(arg.to_str(), Some("--depth" | "--progress")) {
            post_out.push(arg.clone());
            if let Some(next) = rest.get(offset + 1) {
                post_out.push(next.clone());
                offset += 2;
            } else {
                offset += 1;
            }
            continue;
        }
        if arg == "-q" || arg == "--quiet" {
            apply_quiet(&mut verbosity);
            offset += 1;
            continue;
        }
        if arg == "-v" || arg == "--verbose" {
            apply_verbose(&mut verbosity);
            offset += 1;
            continue;
        }
        if let Some(s) = arg.to_str()
            && s.starts_with('-')
            && !s.starts_with("--")
            && s.len() > 1
        {
            let chars_str = &s[1..];
            if let Some(r_pos) = chars_str.find('r') {
                let before_r = &chars_str[..r_pos];
                if before_r.bytes().all(|b| b == b'q' || b == b'v') {
                    for b in before_r.bytes() {
                        if b == b'q' {
                            apply_quiet(&mut verbosity);
                        } else {
                            apply_verbose(&mut verbosity);
                        }
                    }
                    let value = &chars_str[r_pos + 1..];
                    if value.is_empty() {
                        post_out.push(std::ffi::OsString::from("--rebase"));
                    } else {
                        post_out.push(std::ffi::OsString::from(format!("--rebase={value}")));
                    }
                    offset += 1;
                    continue;
                }
            } else if chars_str.bytes().all(|b| b == b'q' || b == b'v') {
                for b in chars_str.bytes() {
                    if b == b'q' {
                        apply_quiet(&mut verbosity);
                    } else {
                        apply_verbose(&mut verbosity);
                    }
                }
                offset += 1;
                continue;
            }
        }
        post_out.push(arg.clone());
        offset += 1;
    }

    if verbosity < 0 {
        prefix_out.push(std::ffi::OsString::from("--quiet"));
    } else if verbosity > 0 {
        prefix_out.push(std::ffi::OsString::from("--verbose"));
    }
    prefix_out.extend(post_out);
    prefix_out
}

/// Resolve effective `quiet` for `libra am` by comparing the last command-line
/// position of `-q`/`--quiet` (root or subcommand) against `--no-quiet` via
/// `clap::ArgMatches::indices_of` (issues/547 AM-08).
///
/// `--machine` ALWAYS forces `quiet = true` and is never overridden by
/// `--no-quiet` (preserving the `OutputConfig::resolve` contract).
fn resolve_am_quiet_from_argv(
    args_quiet: bool,
    args_machine: bool,
    am_no_quiet: bool,
    argv: &[std::ffi::OsString],
) -> CliResult<bool> {
    if args_machine {
        return Ok(true);
    }
    if !am_no_quiet {
        return Ok(args_quiet);
    }
    if !args_quiet {
        return Ok(false);
    }
    let Some((am_index, from_double_dash)) = find_subcommand_index(argv) else {
        return Ok(args_quiet);
    };
    if from_double_dash || !matches!(argv.get(am_index), Some(name) if name == "am") {
        return Ok(args_quiet);
    }
    let mut root_cmd = <Cli as clap::CommandFactory>::command();
    root_cmd.build();
    let am_cmd = root_cmd
        .find_subcommand("am")
        .ok_or_else(|| {
            CliError::fatal("failed to locate `am` command definition for quiet resolution")
                .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
        })?
        .clone();
    let am_matches = am_cmd
        .try_get_matches_from(&argv[am_index..])
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to recover `am` quiet option order after successful CLI parsing: {error}"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
        })?;
    let last_no_quiet = (am_matches.value_source("no_quiet")
        == Some(clap::parser::ValueSource::CommandLine))
    .then(|| {
        am_matches
            .indices_of("no_quiet")
            .and_then(|indices| indices.max())
    })
    .flatten();
    let last_sub_quiet = (am_matches.value_source("quiet")
        == Some(clap::parser::ValueSource::CommandLine))
    .then(|| {
        am_matches
            .indices_of("quiet")
            .and_then(|indices| indices.max())
    })
    .flatten();
    match (last_sub_quiet, last_no_quiet) {
        // A `-q`/`--quiet` appeared after `am`: compare indices in the same
        // subcommand argv slice; last one wins.
        (Some(q_idx), Some(nq_idx)) => Ok(q_idx > nq_idx),
        // Only root-level `-q`/`--quiet` appeared (before `am`), while
        // `--no-quiet` appeared after `am`: `--no-quiet` wins.
        (None, Some(_)) => Ok(false),
        // Defensive fallback if `--no-quiet` wasn't matched.
        (_, None) => Ok(args_quiet),
    }
}

fn resolve_symbolic_ref_output_quiet_from_argv(
    args_quiet: bool,
    argv: &[std::ffi::OsString],
) -> CliResult<bool> {
    if !args_quiet {
        return Ok(false);
    }
    let Some((command_index, from_double_dash)) = find_subcommand_index(argv) else {
        return Ok(args_quiet);
    };
    if !matches!(argv.get(command_index), Some(name) if name == "symbolic-ref") {
        return Ok(args_quiet);
    }
    let root_end = if from_double_dash {
        command_index - 1
    } else {
        command_index
    };
    let mut root_argv = argv[..root_end].to_vec();
    root_argv.push(std::ffi::OsString::from("symbolic-ref"));
    let root_only = Cli::try_parse_from(root_argv).map_err(|error| {
        CliError::fatal(format!(
            "failed to recover root quiet option after successful CLI parsing: {error}"
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
    })?;
    Ok(root_only.quiet)
}

fn rewrite_reset_pathspec_separator_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let subcommand = find_subcommand_index(&args);
    let Some((reset_index, from_double_dash)) = subcommand else {
        return args;
    };
    if !matches!(args.get(reset_index), Some(name) if name == "reset") {
        return args;
    }

    // Scan tokens after `reset` to locate the first `--end-of-options` (before
    // any `--`) and the first `--` pathspec separator (skipping option values
    // before `--end-of-options`).
    let mut end_of_options_index: Option<usize> = None;
    let mut separator_index: Option<usize> = None;
    let mut idx = reset_index + 1;
    while idx < args.len() {
        let token = &args[idx];
        if token == "--" {
            separator_index = Some(idx);
            break;
        }
        if end_of_options_index.is_none()
            && let Some(text) = token.to_str()
        {
            if text == "--end-of-options" {
                end_of_options_index = Some(idx);
                idx += 1;
                continue;
            }
            if reset_flag_takes_separate_value(text) {
                idx += 2;
                continue;
            }
        }
        idx += 1;
    }

    if end_of_options_index.is_none() && separator_index.is_none() {
        return args;
    }

    let mut out = Vec::with_capacity(args.len() + 3);
    if from_double_dash {
        for (i, arg) in args.iter().enumerate().take(reset_index + 1) {
            if i + 1 == reset_index && arg == "--" {
                continue;
            }
            out.push(arg.clone());
        }
    } else {
        out.extend(args.iter().take(reset_index + 1).cloned());
    }

    match (end_of_options_index, separator_index) {
        (None, Some(sep)) => {
            let has_target_before_separator =
                reset_has_positional_target_before_separator(&args, reset_index + 1, sep);
            for arg in args.iter().take(sep).skip(reset_index + 1) {
                out.push(arg.clone());
            }
            out.push(std::ffi::OsString::from(format!(
                "--{}",
                command::reset::RESET_PATHSPEC_SEPARATOR_FLAG
            )));
            if !has_target_before_separator && args.get(sep + 1).is_some() {
                out.push(std::ffi::OsString::from(
                    command::reset::DEFAULT_RESET_TARGET,
                ));
            }
            out.push(std::ffi::OsString::from("--"));
            out.extend(args.iter().skip(sep + 1).cloned());
        }
        (Some(eoo), None) => {
            for arg in args.iter().take(eoo).skip(reset_index + 1) {
                out.push(arg.clone());
            }
            if eoo + 1 < args.len() {
                out.push(std::ffi::OsString::from("--"));
                out.extend(args.iter().skip(eoo + 1).cloned());
            }
        }
        (Some(eoo), Some(sep)) => {
            // Everything between `eoo` and `sep` is a literal operand (even if
            // it starts with `-`), so it counts as a target before `--`.
            let has_target_before_separator =
                reset_has_positional_target_before_separator(&args, reset_index + 1, eoo)
                    || (eoo + 1 < sep);
            for arg in args.iter().take(eoo).skip(reset_index + 1) {
                out.push(arg.clone());
            }
            out.push(std::ffi::OsString::from(format!(
                "--{}",
                command::reset::RESET_PATHSPEC_SEPARATOR_FLAG
            )));
            out.push(std::ffi::OsString::from("--"));
            if !has_target_before_separator && args.get(sep + 1).is_some() {
                out.push(std::ffi::OsString::from(
                    command::reset::DEFAULT_RESET_TARGET,
                ));
            }
            out.extend(args[eoo + 1..sep].iter().cloned());
            out.extend(args.iter().skip(sep + 1).cloned());
        }
        (None, None) => return args,
    }

    out
}

/// `FIX-AD-01`: inject the hidden pathspec-separator sentinel for `show` when
/// the user wrote `--`, so a bare pathspec with no revision means `HEAD`
/// (Git parity). Arity-free: it only adds a flag right after the subcommand.
/// WT-08 (ADR-WT-06): an omitted `stash` subcommand is `stash push`.
///
/// - `libra stash` (nothing after it) -> `stash push`
/// - `libra stash -m x` / `libra stash -- a.txt` (first token starts with `-`)
///   -> `stash push <rest>`
/// - a known subcommand (`push`/`pop`/`apply`/`list`/`show`/`drop`/`branch`/
///   `clear`/`save`/`create`) is left alone
/// - anything else is a usage error with Git's wording (git 2.55.0:
///   `subcommand wasn't specified; 'push' can't be assumed due to unexpected
///   token 'foo'`, exit 128; Libra keeps its usage exit 129)
fn rewrite_bare_stash_args(args: Vec<std::ffi::OsString>) -> CliResult<Vec<std::ffi::OsString>> {
    let Some((stash_index, _from_double_dash)) = find_subcommand_index(&args) else {
        return Ok(args);
    };
    if !matches!(args.get(stash_index), Some(name) if name == "stash") {
        return Ok(args);
    }
    let Some(next) = args.get(stash_index + 1) else {
        let mut out = args;
        out.push(std::ffi::OsString::from("push"));
        return Ok(out);
    };
    let next = next.to_string_lossy().into_owned();
    if next.starts_with('-') {
        // `-h`/`--help` must reach the TOP-LEVEL stash help (subcommand list
        // and the EXAMPLES banner), exactly like Git; inserting `push` here
        // would render `stash push --help` instead.
        if matches!(next.as_str(), "-h" | "--help") {
            return Ok(args);
        }
        let mut out = Vec::with_capacity(args.len() + 1);
        out.extend(args.iter().take(stash_index + 1).cloned());
        out.push(std::ffi::OsString::from("push"));
        out.extend(args.iter().skip(stash_index + 1).cloned());
        return Ok(out);
    }
    const SUBCOMMANDS: &[&str] = &[
        "push", "pop", "apply", "list", "show", "drop", "branch", "clear", "save", "create",
    ];
    if SUBCOMMANDS.contains(&next.as_str()) {
        return Ok(args);
    }
    Err(CliError::command_usage(format!(
        "subcommand wasn't specified; 'push' can't be assumed due to unexpected token '{next}'"
    ))
    .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments))
}

fn rewrite_show_pathspec_separator_args(args: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some((show_index, _from_double_dash)) = find_subcommand_index(&args) else {
        return args;
    };
    if !matches!(args.get(show_index), Some(name) if name == "show") {
        return args;
    }
    let has_separator = args.iter().skip(show_index + 1).any(|arg| arg == "--");
    if !has_separator {
        return args;
    }
    // A trailing `--` carries no pathspec, so the sentinel must not fire —
    // otherwise `show HEAD --` would shift HEAD into the pathspec list
    // (`FIX-AD-01` review P1-2).
    if args.last().is_some_and(|arg| arg == "--") {
        return args;
    }
    let mut out = Vec::with_capacity(args.len() + 1);
    out.extend(args.iter().take(show_index + 1).cloned());
    out.push(std::ffi::OsString::from(format!(
        "--{}",
        command::show::SHOW_PATHSPEC_SEPARATOR_FLAG
    )));
    out.extend(args.iter().skip(show_index + 1).cloned());
    out
}

fn reset_has_positional_target_before_separator(
    args: &[std::ffi::OsString],
    start: usize,
    separator_index: usize,
) -> bool {
    let mut index = start;
    while index < separator_index {
        // A non-UTF-8 token is never one of these ASCII flags, so it is the
        // positional target this is looking for.
        let Some(arg) = args[index].to_str() else {
            return true;
        };
        if reset_flag_takes_separate_value(arg) {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return true;
    }
    false
}

fn reset_flag_takes_separate_value(arg: &str) -> bool {
    matches!(
        arg,
        "--pathspec-from-file"
            | "--color"
            | "--progress"
            | "--max-connections"
            | "-U"
            | "--unified"
            | "--inter-hunk-context"
    )
}

/// `libra ui` (global flags allowed before or after the subcommand).
///
fn ui_config_override_error() -> CliError {
    CliError::command_usage("root '-c' configuration overrides are not supported with 'libra ui'")
        .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
        .with_hint("run 'libra ui' without '-c' overrides")
}

/// If `args` targets `libra ui` together with one or more root `-c`
/// configuration overrides, return a fixed operand-free usage refusal before
/// the process main thread can enter the GUI launch branch (CO-31).
pub fn ui_config_override_rejection(args: &[std::ffi::OsString]) -> Option<CliError> {
    // `ui` has no aliases or abbreviated spelling. Clap remains authoritative
    // when the literal occurs anywhere, including as an option value.
    if !args.iter().skip(1).any(|arg| arg == "ui") {
        return None;
    }
    match Cli::try_parse_from(args.to_vec()) {
        Ok(cli) if matches!(cli.command, Commands::Ui(_)) && !cli.config_overrides.is_empty() => {
            Some(ui_config_override_error())
        }
        _ => None,
    }
}

/// The decision is delegated to clap instead of scanning trailing tokens by
/// hand: every `global = true` flag is accepted on either side of the
/// subcommand, so `libra ui --no-pager` / `libra ui --json` must reach the
/// window rather than the dispatcher (which cannot own the main thread).
/// Help/version requests, root `-c` overrides (CO-31), and invalid arguments
/// stay off the GUI launch path so they keep their usage output and exit codes.
///
/// The process entry point uses this to open the window on the main thread
/// instead of the CLI worker thread.
pub fn ui_window_launch(args: &[std::ffi::OsString]) -> bool {
    // `ui` has no aliases or abbreviated spelling. Clap remains authoritative
    // when the literal occurs anywhere, including as an option value.
    if !args.iter().skip(1).any(|arg| arg == "ui") {
        return false;
    }
    match Cli::try_parse_from(args.to_vec()) {
        Ok(cli) => matches!(cli.command, Commands::Ui(_)) && cli.config_overrides.is_empty(),
        Err(_) => false,
    }
}

/// Derive whether a leading root option token consumes the following argv token
/// as its value from the live compiled clap metadata (issue #552 P1-3).
///
/// - Required-value options (`--progress`, `--max-connections`, `-C`, `-c`,
///   `--namespace`, plus pre-clap `--git-dir` / `--work-tree`) consume the next
///   token when passed without `=` or an attached short-option tail.
/// - Optional-value options with `require_equals = true` (`--color`, `--json`,
///   `-J`) never consume the next token.
/// - Boolean flags never consume the next token.
fn root_option_takes_separate_value(root_cmd: &clap::Command, token: &str) -> bool {
    if token.contains('=') {
        return false;
    }
    if let Some(long_name) = token.strip_prefix("--") {
        if matches!(long_name, "git-dir" | "work-tree") {
            return true;
        }
        return root_cmd.get_arguments().any(|arg| {
            arg.get_long() == Some(long_name)
                && arg.get_action().takes_values()
                && !arg.is_require_equals_set()
                && arg
                    .get_num_args()
                    .is_none_or(|range| range.min_values() > 0)
        });
    }
    if let Some(short_rest) = token.strip_prefix('-')
        && !short_rest.is_empty()
    {
        let mut remaining = short_rest;
        while let Some(short_ch) = remaining.chars().next() {
            remaining = &remaining[short_ch.len_utf8()..];
            let Some(arg) = root_cmd
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short_ch))
            else {
                return false;
            };
            if arg.get_action().takes_values() {
                if !remaining.is_empty() || arg.is_require_equals_set() {
                    return false;
                }
                return arg
                    .get_num_args()
                    .is_none_or(|range| range.min_values() > 0);
            }
        }
    }
    false
}

/// Detect a non-UTF-8 root option token that carries an attached value
/// (such as `-c<non-utf8>`, `-qc<non-utf8>`, `-C<non-utf8>`, or
/// `--git-dir=<non-utf8>`) so `find_subcommand_index` skips it as a single
/// root flag rather than mistaking it for the subcommand token.
fn is_joined_non_utf8_root_option(root_cmd: &clap::Command, token: &std::ffi::OsStr) -> bool {
    let bytes = token.as_encoded_bytes();
    if let Some(rest) = bytes.strip_prefix(b"--") {
        if let Some(eq_pos) = rest.iter().position(|&b| b == b'=')
            && let Ok(name) = std::str::from_utf8(&rest[..eq_pos])
        {
            if matches!(name, "git-dir" | "work-tree") {
                return true;
            }
            return root_cmd
                .get_arguments()
                .any(|arg| arg.get_long() == Some(name) && arg.get_action().takes_values());
        }
        return false;
    }
    if bytes.len() > 2 && bytes[0] == b'-' {
        for (pos, &b) in bytes[1..].iter().enumerate() {
            if !b.is_ascii() {
                return false;
            }
            let short_ch = b as char;
            let Some(arg) = root_cmd
                .get_arguments()
                .find(|arg| arg.get_short() == Some(short_ch))
            else {
                return false;
            };
            if arg.get_action().takes_values() {
                return pos + 1 < bytes.len() - 1;
            }
        }
    }
    false
}

fn check_protected_raw_override_bytes(raw_operand: &[u8]) -> CliResult<()> {
    let key_bytes = match raw_operand.iter().position(|&b| b == b'=') {
        Some(eq_pos) => &raw_operand[..eq_pos],
        None => raw_operand,
    };
    let Ok(raw_key) = std::str::from_utf8(key_bytes) else {
        return Ok(());
    };
    if crate::internal::config::is_protected_cli_override_key(raw_key) {
        let canonical_key = crate::internal::config::ConfigKeyIdentity::parse(raw_key)
            .map(|id| id.canonical_key())
            .unwrap_or_else(|_| raw_key.to_ascii_lowercase());
        let err =
            crate::internal::config::ConfigOverrideParseError::ProtectedKey { key: canonical_key };
        return Err(CliError::command_usage(err.to_string())
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

/// Check a joined `-c<rest>` operand where clap may accept `-c=<key>=<value>`
/// as well as `-c<key>=<value>` (ADR-CFG-05, CO-15).
fn check_protected_joined_override_bytes(raw_rest: &[u8]) -> CliResult<()> {
    check_protected_raw_override_bytes(raw_rest)?;
    if let Some(after_eq) = raw_rest.strip_prefix(b"=") {
        check_protected_raw_override_bytes(after_eq)?;
    }
    Ok(())
}

/// Collect values belonging to protected `-c <key>=<value>` overrides from
/// raw leading argv tokens so `classify_parse_error` can redact them as
/// defense-in-depth without ever modifying plain non-protected diagnostics
/// (ADR-CFG-05, CO-15).
fn collect_protected_override_values(argv: &[std::ffi::OsString]) -> Vec<String> {
    let mut values = Vec::new();
    let mut record = |operand: &str| {
        let candidate = operand.strip_prefix('=').unwrap_or(operand);
        if let Some((raw_key, val)) = candidate.split_once('=')
            && !val.is_empty()
            && crate::internal::config::is_protected_cli_override_key(raw_key)
        {
            values.push(val.to_string());
        }
    };
    let mut i = 1;
    while i < argv.len() {
        let Some(arg) = argv[i].to_str() else {
            i += 1;
            continue;
        };
        if arg == "--" || !arg.starts_with('-') {
            break;
        }
        if arg == "-c" {
            if let Some(next) = argv.get(i + 1).and_then(|v| v.to_str()) {
                record(next);
            }
            i = (i + 2).min(argv.len());
            continue;
        }
        if let Some(rest) = arg.strip_prefix("-c") {
            record(rest);
        } else if !arg.starts_with("--")
            && let Some(pos) = arg[1..].find('c')
        {
            let rest = &arg[1 + pos + 1..];
            if !rest.is_empty() {
                record(rest);
            } else if let Some(next) = argv.get(i + 1).and_then(|v| v.to_str()) {
                record(next);
            }
        }
        i += 1;
    }
    values
}

fn redact_protected_values(mut text: String, protected_values: &[String]) -> String {
    for val in protected_values {
        if !val.is_empty() && text.contains(val.as_str()) {
            text = text.replace(val.as_str(), "<REDACTED>");
        }
    }
    text
}

/// Pre-clap raw-argv scan rejecting reserved and protected `-c <key>=<value>`
/// overrides BEFORE alias expansion, rewrites, clap parsing, repository
/// discovery, or any persistent config/DB open (ADR-CFG-02, ADR-CFG-05,
/// CO-14, CO-27, CO-28, CO-15).
///
/// Only leading root options before the subcommand or `--` are inspected;
/// subcommand-local `-c` options are untouched, and override values are never
/// copied into error messages.
fn reject_protected_root_config_overrides(
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> CliResult<()> {
    let mut i = 1;
    while i < argv.len() {
        let raw = &argv[i];
        let Some(arg) = raw.to_str() else {
            let bytes = raw.as_encoded_bytes();
            if bytes.len() > 2 && bytes[0] == b'-' && !bytes.starts_with(b"--") {
                let mut matched_joined = false;
                for (pos, &b) in bytes[1..].iter().enumerate() {
                    if !b.is_ascii() {
                        break;
                    }
                    let short_ch = b as char;
                    let Some(meta) = root_cmd
                        .get_arguments()
                        .find(|a| a.get_short() == Some(short_ch))
                    else {
                        break;
                    };
                    if meta.get_action().takes_values() {
                        if pos + 1 < bytes.len() - 1 {
                            matched_joined = true;
                            if short_ch == 'c' {
                                check_protected_joined_override_bytes(&bytes[1 + pos + 1..])?;
                            }
                        }
                        break;
                    }
                }
                if matched_joined {
                    i += 1;
                    continue;
                }
            }
            if is_joined_non_utf8_root_option(root_cmd, raw) {
                i += 1;
                continue;
            }
            return Ok(());
        };

        if arg == "--" || !arg.starts_with('-') {
            return Ok(());
        }
        if arg == "--progress" {
            let next = argv.get(i + 1).and_then(|n| n.to_str());
            match next {
                Some("clone") => i += 1,
                Some(n) if n.starts_with('-') => i += 1,
                _ => i = (i + 2).min(argv.len()),
            }
            continue;
        }
        if arg.starts_with("--") {
            if root_option_takes_separate_value(root_cmd, arg) {
                i = (i + 2).min(argv.len());
            } else {
                i += 1;
            }
            continue;
        }

        // Short root flag or cluster (`-c <op>`, `-c<op>`, `-qc <op>`, `-qc<op>`, `-C <dir>`, ...).
        let short_rest = &arg[1..];
        let mut advance = 1usize;
        let mut remaining = short_rest;
        while let Some(short_ch) = remaining.chars().next() {
            remaining = &remaining[short_ch.len_utf8()..];
            let Some(meta) = root_cmd
                .get_arguments()
                .find(|a| a.get_short() == Some(short_ch))
            else {
                break;
            };
            if meta.get_action().takes_values() {
                if short_ch == 'c' {
                    if !remaining.is_empty() {
                        check_protected_joined_override_bytes(remaining.as_bytes())?;
                    } else if let Some(operand) = argv.get(i + 1) {
                        check_protected_raw_override_bytes(operand.as_encoded_bytes())?;
                        advance = 2;
                    }
                } else if remaining.is_empty()
                    && !meta.is_require_equals_set()
                    && meta
                        .get_num_args()
                        .is_none_or(|range| range.min_values() > 0)
                {
                    advance = 2;
                }
                break;
            }
        }
        i = (i + advance).min(argv.len());
    }
    Ok(())
}

/// Locate the first non-flag token in `args` and return its index plus whether it was
/// produced by an explicit `--` separator.
///
/// Boundary conditions:
/// - Skips over any leading flags (`-x`, `--long`) so `libra --json status` still
///   identifies `status` as the subcommand.
/// - Consumes the following token for required-value root options (`-c`, `-C`,
///   `--max-connections`, `--namespace`, `--git-dir`, `--work-tree`) even when
///   that operand starts with `-` or is non-UTF-8, without consuming past the
///   end of `args`.
/// - When `--` appears, the *next* argument is treated as the subcommand and the
///   returned `bool` is `true` to signal the caller to drop the separator. Returns
///   `None` if `--` is the last token.
/// - Returns `None` when no non-flag token exists (e.g. argv is `["libra"]` or
///   `["libra", "--help"]`).
fn find_subcommand_index(args: &[std::ffi::OsString]) -> Option<(usize, bool)> {
    // Most calls start with a bare subcommand. No root option can consume
    // this token. Only build the full grammar when a flag needs inspection.
    if !args.get(1)?.as_encoded_bytes().starts_with(b"-") {
        return Some((1, false));
    }
    let root_cmd = <Cli as clap::CommandFactory>::command();
    find_subcommand_with_root(args, &root_cmd)
}

fn find_subcommand_with_root(
    args: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> Option<(usize, bool)> {
    let mut i = 1;
    while i < args.len() {
        // A token that is not valid UTF-8 is either a joined root option
        // carrying non-UTF-8 bytes (`-c<bytes>`, `-C<bytes>`, `--opt=<bytes>`)
        // or the first non-flag token — the subcommand position.
        let Some(arg) = args[i].to_str() else {
            if is_joined_non_utf8_root_option(root_cmd, &args[i]) {
                i += 1;
                continue;
            }
            return Some((i, false));
        };
        if arg == "--" {
            return if i + 1 < args.len() {
                Some((i + 1, true))
            } else {
                None
            };
        }
        if arg == "--progress" {
            // A bare global `--progress` immediately before `clone` is a
            // boolean flag; the next token is the subcommand, not a mode value.
            // When another flag follows, skip only `--progress` so that the
            // next iteration can consume that flag and its own value.
            let next = args.get(i + 1).and_then(|next| next.to_str());
            match next {
                Some("clone") => {
                    i += 1;
                    continue;
                }
                Some(next) if next.starts_with('-') => {
                    i += 1;
                    continue;
                }
                _ => {
                    i = (i + 2).min(args.len());
                    continue;
                }
            }
        }
        if !arg.starts_with('-') {
            return Some((i, false));
        }
        if root_option_takes_separate_value(root_cmd, arg) {
            i = (i + 2).min(args.len());
            continue;
        }
        i += 1;
    }
    None
}

fn normalize_log_identity_patterns(
    args: Vec<std::ffi::OsString>,
) -> (Vec<std::ffi::OsString>, command::log::LogIdentityFilters) {
    let Some((command_index, _)) = find_subcommand_index(&args) else {
        return (args, command::log::LogIdentityFilters::default());
    };
    if !matches!(
        args.get(command_index).and_then(|value| value.to_str()),
        Some("log" | "hist" | "history")
    ) {
        return (args, command::log::LogIdentityFilters::default());
    }

    let mut rewritten = args[..=command_index].to_vec();
    let mut identity_filters = command::log::LogIdentityFilters::default();
    let mut author_seen = false;
    let mut committer_seen = false;
    let mut index = command_index + 1;
    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            rewritten.push(args[index].clone());
            index += 1;
            continue;
        };
        if token == "--" {
            rewritten.extend(args[index..].iter().cloned());
            break;
        }

        if let Some(pattern) = token.strip_prefix("--author=") {
            identity_filters.authors.push(pattern.to_string());
            if !author_seen {
                rewritten.push(args[index].clone());
                author_seen = true;
            }
            index += 1;
            continue;
        }
        if let Some(pattern) = token.strip_prefix("--committer=") {
            identity_filters.committers.push(pattern.to_string());
            if !committer_seen {
                rewritten.push(args[index].clone());
                committer_seen = true;
            }
            index += 1;
            continue;
        }

        let flag = match token {
            "--author" => Some((&mut author_seen, &mut identity_filters.authors)),
            "--committer" => Some((&mut committer_seen, &mut identity_filters.committers)),
            _ => None,
        };
        if let (Some((seen, patterns)), Some(pattern)) = (flag, args.get(index + 1))
            && let Some(pattern) = pattern.to_str()
            && !pattern.starts_with('-')
        {
            patterns.push(pattern.to_string());
            if !*seen {
                rewritten.push(args[index].clone());
                rewritten.push(args[index + 1].clone());
                *seen = true;
            }
            index += 2;
            continue;
        }

        rewritten.push(args[index].clone());
        index += 1;
    }

    (rewritten, identity_filters)
}

fn is_short_number_flag(arg: &str) -> bool {
    if !arg.starts_with('-') || arg.len() < 2 {
        return false;
    }
    let rest = &arg[1..];
    rest.chars().all(|c| c.is_ascii_digit())
}

/// Inputs that look like top-level subcommands but should be redirected elsewhere.
/// Each entry is (input, hint_message).  Only needed for words that cannot be
/// expressed as a clap `alias` (e.g. they map to a *flag* of another command).
const REDIRECTED_COMMANDS: &[(&str, &str)] =
    &[("import", "You probably want `libra config --import`.")];

/// Build extra hint lines for an unrecognised-subcommand error.
///
/// The hints supplement (never duplicate) clap's built-in "tip: a similar
/// subcommand exists" message.  We only emit our own hints for cases that
/// clap cannot know about – e.g. redirecting `libra import` to
/// `libra config --import`.
fn parse_error_hints(err: &clap::Error) -> Vec<String> {
    let mut hints = Vec::new();

    if let Some(ContextValue::String(cmd)) = err.get(ContextKind::InvalidSubcommand) {
        let cmd_lower = cmd.to_lowercase();

        // Check redirected commands (e.g. `libra import` → `libra config --import`).
        for &(input, message) in REDIRECTED_COMMANDS {
            if cmd_lower == input {
                hints.push(message.to_string());
            }
        }
    }
    hints
}

fn push_unique_hint(hints: &mut Vec<String>, hint: String) {
    if !hint.is_empty() && !hints.iter().any(|existing| existing == &hint) {
        hints.push(hint);
    }
}

fn top_level_unknown_command_hints(err: &clap::Error) -> Vec<String> {
    let mut hints = parse_error_hints(err);

    if let Some(ContextValue::Strings(suggestions)) = err.get(ContextKind::SuggestedSubcommand) {
        match suggestions.as_slice() {
            [] => {}
            [suggestion] => push_unique_hint(
                &mut hints,
                format!("a similar subcommand exists: '{suggestion}'"),
            ),
            suggestions => {
                let suggestions = suggestions
                    .iter()
                    .map(|suggestion| format!("'{suggestion}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                push_unique_hint(
                    &mut hints,
                    format!("similar subcommands exist: {suggestions}"),
                );
            }
        }
    }

    if let Some(ContextValue::StyledStrs(suggestions)) = err.get(ContextKind::Suggested) {
        for suggestion in suggestions {
            push_unique_hint(&mut hints, suggestion.to_string().trim().to_string());
        }
    }

    hints
}

fn parse_error_components(err: &clap::Error) -> (String, Option<String>, Vec<String>) {
    let rendered = err.to_string();
    let mut message = None;
    let mut usage_lines = Vec::new();
    let mut hints = Vec::new();

    for line in rendered.lines() {
        let trimmed = line.trim_start();
        if let Some(tip) = trimmed.strip_prefix("tip:") {
            hints.push(tip.trim().to_string());
            continue;
        }
        if message.is_none() {
            if let Some(msg) = trimmed.strip_prefix("error:") {
                message = Some(msg.trim().to_string());
                continue;
            }
            if !trimmed.is_empty() {
                message = Some(trimmed.to_string());
                continue;
            }
        }
        usage_lines.push(line.to_string());
    }

    hints.extend(parse_error_hints(err));

    let usage = if usage_lines.is_empty() {
        None
    } else {
        Some(usage_lines.join("\n").trim().to_string())
    };

    (
        message.unwrap_or_else(|| rendered.trim().to_string()),
        usage,
        hints,
    )
}

fn shell_quote_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    shell_quote_text(&raw)
}

#[cfg(windows)]
fn shell_quote_text(raw: &str) -> String {
    format!("\"{}\"", raw)
}

#[cfg(not(windows))]
fn shell_quote_text(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\"'\"'"))
}

fn git_conversion_hint(location: &utils::util::GitRepositoryLocation) -> String {
    let command = if location.is_bare {
        "libra init --bare --from-git-repository ."
    } else {
        "libra init --from-git-repository ."
    };
    let current = utils::util::normalize_canonical_path(
        utils::util::cur_dir()
            .canonicalize()
            .unwrap_or_else(|_| utils::util::cur_dir()),
    );

    if current == location.root {
        format!("run '{command}' to convert this Git repository to Libra.")
    } else {
        format!("run: cd {} && {command}", shell_quote_path(&location.root))
    }
}

fn repo_not_found_error(path: Option<&Path>) -> CliError {
    let mut error = CliError::repo_not_found();
    if let Some(location) = utils::util::find_git_repository(path) {
        error = error.with_priority_hint(git_conversion_hint(&location));
    }
    error
}

/// Map a repository-resolution failure without masking actionable states:
/// only a genuine NotFound renders the classic "not a libra repository"
/// message — a detached-from-registry marker or a corrupt commondir carries
/// its own remedy (re-add/repair) and must reach the user verbatim.
fn repo_resolution_error(error: std::io::Error, path: Option<&Path>) -> CliError {
    if error.kind() == std::io::ErrorKind::NotFound {
        let mut cli_error = repo_not_found_error(path);
        if error
            .get_ref()
            .is_some_and(|detail| detail.is::<utils::util::GlobalHomeNotRepository>())
        {
            cli_error = cli_error.with_priority_hint(error.to_string());
        }
        return cli_error;
    }
    if error
        .get_ref()
        .is_some_and(|detail| detail.is::<utils::util::ProtectedRepositoryStorage>())
    {
        return CliError::fatal(
            "protected Libra repository storage; use an isolated test repository or an installed Libra release",
        )
        .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid);
    }
    CliError::fatal(error.to_string())
        .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid)
}

struct CommandPreflight {
    storage: Option<std::path::PathBuf>,
    /// When `true`, the repository database is opened through the pooled,
    /// schema-aware connection ([`set_local_hash_kind_for_storage`]), which
    /// auto-applies any pending migrations. When `false`, a read-only raw
    /// connection is used instead so the on-disk schema is left untouched
    /// (e.g. read-only `hash-object` / `verify-pack`).
    upgrade_schema: bool,
    set_hash_kind: bool,
}

impl CommandPreflight {
    fn none() -> Self {
        Self {
            storage: None,
            upgrade_schema: false,
            set_hash_kind: false,
        }
    }

    fn sha1_without_repo() -> Self {
        Self {
            storage: None,
            upgrade_schema: false,
            set_hash_kind: true,
        }
    }

    fn repo(storage: std::path::PathBuf) -> Self {
        Self {
            storage: Some(storage),
            upgrade_schema: true,
            set_hash_kind: true,
        }
    }

    fn repo_hash_kind_without_schema_guard(storage: std::path::PathBuf) -> Self {
        Self {
            storage: Some(storage),
            upgrade_schema: false,
            set_hash_kind: true,
        }
    }
}

/// Refuse to run in a repository whose `init --from-git-repository` never
/// finished (ADR-IG-04, issue #487). One `stat`: the marker is only present
/// while a conversion is in progress or after it was hard-killed.
fn interrupted_conversion_refusal(storage: &std::path::Path) -> Option<CliError> {
    let marker = command::init_conversion::read_marker(storage)?;
    let hint = command::init_conversion::manual_recovery_hint(storage);
    let live_hint = "wait for the running conversion to finish, then retry";
    match marker {
        Ok(marker) if !marker.has_verifiable_owner() => Some(
            CliError::fatal(format!(
                "this repository holds an incomplete Git conversion from '{}'; its owner cannot be verified on this host or boot",
                marker.source
            ))
            .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid)
            .with_hint("confirm no conversion is running on any host before manual recovery")
            .with_hint(hint),
        ),
        Ok(marker) if marker.owner_is_live() => Some(
            CliError::fatal(format!(
                "a Git conversion is in progress (pid {}); this repository is not ready",
                marker.owner.pid
            ))
            .with_stable_code(utils::error::StableErrorCode::ConflictOperationBlocked)
            .with_hint(live_hint),
        ),
        Ok(marker) => Some(
            CliError::fatal(format!(
                "this repository holds an incomplete Git conversion from '{}'; it has no imported history",
                marker.source
            ))
            .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid)
            .with_hint(format!(
                "retry the conversion with 'libra init --from-git-repository {}', or recover manually",
                marker.source
            ))
            .with_hint(hint),
        ),
        Err(error) => Some(
            CliError::fatal(error.message(storage))
                .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid)
                .with_hint(hint),
        ),
    }
}

/// plan-20260714 Part C W0 (§C.11, Codex R19 follow-up): an unconfirmed
/// mutating repair is refused before any side effect, so it must not take
/// the migration-applying preflight. Mirrors
/// `command::worktree::legacy::repair_invocation_refused_without_confirmation`;
/// the FUSE surface never exposes `--resolve-identity`, so that arm exists
/// only when compilation routes straight to the legacy module.
fn repair_invocation_refused_without_confirmation(
    command: &command::worktree::WorktreeSubcommand,
) -> bool {
    use command::worktree::WorktreeSubcommand;
    let WorktreeSubcommand::Repair {
        migrate_layout,
        index_paths,
        dry_run,
        confirm,
        ..
    } = command
    else {
        return false;
    };
    #[cfg(not(all(unix, feature = "worktree-fuse")))]
    if matches!(
        command,
        WorktreeSubcommand::Repair {
            resolve_identity: true,
            ..
        }
    ) {
        return !matches!(command, WorktreeSubcommand::Repair { yes: true, .. });
    }
    !(*confirm || (*migrate_layout || *index_paths) && *dry_run)
}

/// The checkout-family commands materialise the whole tree, so a sparse
/// checkout (`core.sparseCheckout=true`) is not implemented for them yet: they
/// fail closed instead of silently writing files outside the sparse view.
async fn enforce_sparse_checkout_guard(command: &Commands) -> CliResult<()> {
    let guarded = matches!(
        command,
        // `checkout`, `switch`, `reset`, `restore`, and `merge` now honor
        // active `.libra/info/sparse-checkout` rules (`CFP-17` / `CSR2-01`).
        Commands::Pull(_) | Commands::Rebase(_) | Commands::CherryPick(_) | Commands::Stash(_)
    );
    if !guarded {
        return Ok(());
    }
    // Reading configuration needs a repository; outside one the command's own
    // preflight reports the missing repository.
    if crate::utils::util::try_get_storage_path(None).is_err() {
        return Ok(());
    }
    let enabled = crate::internal::config::ConfigKv::get("core.sparseCheckout")
        .await
        .ok()
        .flatten()
        .map(|entry| {
            matches!(
                entry.value.trim().to_ascii_lowercase().as_str(),
                "true" | "1" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    if !enabled {
        return Ok(());
    }
    Err(CliError::command_usage(
        "this command cannot run in a sparse checkout yet: it would materialise the whole \
         working tree instead of the configured sparse view",
    )
    .with_stable_code(crate::utils::error::StableErrorCode::Unsupported)
    .with_hint("unset `core.sparseCheckout` or use a full checkout to run this command"))
}

fn command_preflight(command: &Commands, structured_output: bool) -> CliResult<CommandPreflight> {
    match command {
        // Hook frames are untrusted input. All installed `libra hooks` and
        // legacy hidden `libra agent hooks` entries resolve storage lazily,
        // after ingress validation, so malformed input receives the stable
        // envelope error rather than an unrelated repository/lease failure.
        // Codex additionally needs this outside a Libra repository so it can
        // acknowledge advisory callbacks without blocking the host task.
        Commands::Hooks(_) | Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Hooks(_),
            ..
        }) => Ok(CommandPreflight::none()),
        // `mega2 browser` reads one bounded remote listing (or drives the TUI)
        // and touches no repository object, index or configuration state; it
        // must work outside a repository.
        Commands::Mega2(_) => Ok(CommandPreflight::none()),
        Commands::Init(_)
        | Commands::Clone(_)
        | Commands::Open(_)
        | Commands::LsRemote(_)
        | Commands::ReceivePack(_)
        | Commands::UploadPack(_)
        // `credential` is a Git credential helper: `fill` must be a clean miss
        // (exit 0, no output) even outside a repository, so it touches no objects
        // and skips the hash-kind preflight. It resolves the repo vault lazily.
        | Commands::Credential(_)
        // `completions` renders a shell script from the clap command tree; it
        // reads no objects and works outside a repository.
        | Commands::Completions(_)
        // `version` reports compile-time identity and stable defaults only.
        | Commands::Version(_)
        // `logfile` only inspects env-derived tracing configuration.
        | Commands::Logfile(_)
        | Commands::Ui(_)
        // `upgrade` manages the INSTALLED BINARY next to the executable; it
        // never reads or writes repository state and works outside a repo.
        | Commands::Upgrade(_)
        // `auth` manages host-global tokens in the GLOBAL store; it works
        // outside a repository and touches no objects.
        | Commands::Auth(_)
        | Commands::Login(_)
        | Commands::Whoami(_)
        | Commands::Logout(_)
        // `mailinfo` reads one mail from stdin and writes two ordinary files;
        // it does not inspect repository state or object storage.
        | Commands::Mailinfo(_)
        | Commands::Sandbox(_) => Ok(CommandPreflight::none()),
        // `merge-file` in normal file mode is a standalone three-way text merge
        // over files on disk; it touches no objects and works outside a repository.
        Commands::MergeFile(args) if !args.object_id => Ok(CommandPreflight::none()),
        // M554-12: `merge-file --object-id` reads from the selected repository
        // object store and pins the repository hash kind read-only without
        // mutating schema.
        Commands::MergeFile(args) if args.object_id => {
            let storage = utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        // `cache info` only inspects env/config-derived storage tunables and
        // works outside a repository; `cache evict` deletes local objects, so
        // it takes the standard repo + hash-kind preflight.
        Commands::Cache(cache_args)
            if matches!(cache_args.command, command::cache::CacheCommand::Info) =>
        {
            Ok(CommandPreflight::none())
        }
        Commands::HashObject(args) if !args.write => {
            match utils::util::try_get_storage_path(None) {
                Ok(storage) => Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                    storage,
                )),
                Err(_) => Ok(CommandPreflight::sha1_without_repo()),
            }
        }
        Commands::VerifyPack(_) => match utils::util::try_get_storage_path(None) {
            Ok(storage) => Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            )),
            Err(_) => Ok(CommandPreflight::sha1_without_repo()),
        },
        Commands::CountObjects(_) => match utils::util::try_get_storage_path(None) {
            Ok(storage) => Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            )),
            Err(_) => Ok(CommandPreflight::sha1_without_repo()),
        },
        Commands::CommitGraph(args)
            if matches!(
                &args.command,
                command::commit_graph::CommitGraphSubcommand::Write(w) if w.object_dir.is_some()
            ) || matches!(
                &args.command,
                command::commit_graph::CommitGraphSubcommand::Verify(v) if v.object_dir.is_some()
            ) =>
        {
            match utils::util::try_get_storage_path(None) {
                Ok(storage) => Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                    storage,
                )),
                Err(_) => Ok(CommandPreflight::sha1_without_repo()),
            }
        }
        // `read-tree -n` / `--dry-run` (issues/543 RT-03) validates the
        // target tree and worktree plan without mutating the index, working
        // tree, database schema, or durable object-index repair queue.
        Commands::ReadTree(args) if args.dry_run => {
            let storage = utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        Commands::Prune(args) if args.dry_run => {
            let storage = utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        // `grep --no-index` searches the filesystem directly and works outside a
        // repository, so it needs no storage/hash-kind preflight.
        Commands::Grep(args) if args.no_index => Ok(CommandPreflight::none()),
        // `diff --no-index` (explicit or implicit two-path comparison outside any
        // repository, DFP-18 / #849) still uses repo preflight when inside a repo
        // (for hash kind and config), and falls back to SHA-1 without a repo when
        // no repository is discovered.
        Commands::Diff(args) if args.no_index => match utils::util::try_get_storage_path(None) {
            Ok(storage) => Ok(CommandPreflight::repo(storage)),
            Err(_) => Ok(CommandPreflight::sha1_without_repo()),
        },
        Commands::Diff(args) if args.is_implicit_outside_repo_no_index() => {
            match utils::util::try_get_storage_path(None) {
                Ok(storage) => Ok(CommandPreflight::repo(storage)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(CommandPreflight::sha1_without_repo())
                }
                Err(error) => Err(repo_resolution_error(error, None)),
            }
        }
        Commands::Archive(args) if args.list => Ok(CommandPreflight::none()),
        // `mergetool --tool-help` only probes PATH for built-in merge tools and
        // its handler returns before repository discovery, so it works outside a
        // repository like Git.
        Commands::Mergetool(args) if args.tool_help => Ok(CommandPreflight::none()),
        #[cfg(unix)]
        Commands::Worktree(command::worktree::WorktreeArgs {
            command: command::worktree::WorktreeSubcommand::Umount { .. },
        }) => Ok(CommandPreflight::none()),
        // W0 §C.11: `worktree doctor` is STRICTLY read-only, and applying
        // pending migrations is a WRITE. A diagnostic that silently upgrades
        // the schema of the repository you are diagnosing changes the thing
        // you were trying to observe — and on a repository behind schema, it
        // is the one command you most want to be able to run without
        // committing to an upgrade first.
        Commands::Worktree(command::worktree::WorktreeArgs {
            command: command::worktree::WorktreeSubcommand::Doctor { .. },
        }) => {
            let storage =
                utils::util::try_get_storage_path(None).map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        // W0 §C.11 (Codex R20 follow-up): the `repair --migrate-layout
        // --dry-run` preview is documented as read-only end to end — and
        // applying pending migrations is a WRITE. It takes the same
        // no-migration preflight as `doctor`; the dispatch layers in
        // `worktree.rs`/`worktree-fuse.rs` re-state the same exclusion, and
        // the preview itself never resolves a database connection.
        Commands::Worktree(command::worktree::WorktreeArgs {
            command:
                command::worktree::WorktreeSubcommand::Repair {
                    migrate_layout,
                    index_paths,
                    dry_run: true,
                    ..
                },
        }) if *migrate_layout || *index_paths => {
            let storage =
                utils::util::try_get_storage_path(None).map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        // W0 §C.11 (Codex R19 follow-up): an UNCONFIRMED mutating repair is
        // refused as byte-for-byte side-effect free — and applying pending
        // migrations is a write. Route the would-be-refused invocation
        // through the same no-migration preflight as `doctor` so the refusal
        // cannot irreversibly upgrade an older repository's schema on the
        // way to saying no. Confirmed actions keep the standard preflight:
        // their audit boundary writes by design.
        Commands::Worktree(args)
            if repair_invocation_refused_without_confirmation(&args.command) =>
        {
            let storage =
                utils::util::try_get_storage_path(None).map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        // ADR-I1049-01 / I1049-02: reject invalid worktree add arguments
        // (including path-shaped positional names without `--git-compat`)
        // before opening the repository database or running migrations.
        Commands::Worktree(args)
            if matches!(args.command, command::worktree::WorktreeSubcommand::Add { .. }) =>
        {
            command::worktree::validate_add_before_open(&args.command)?;
            let storage =
                utils::util::try_get_storage_path(None).map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo(storage))
        }
        // Config global/system scopes and ordinary bare-key default reads without
        // explicit repo-scoped flags don't require a repository (ADR-CG-02).
        Commands::Config(cfg)
            if cfg.global
                || cfg.system
                || command::config::is_schema_doctor_request(cfg)
                || (command::config::is_bare_key_default_read(cfg)
                    && !cfg.local
                    && !cfg.worktree
                    && cfg.file.is_none()
                    && cfg.blob.is_none()) =>
        {
            Ok(CommandPreflight::none())
        }
        // `agent doctor` opens the repository database itself so a missing
        // or damaged database is reported without its resolved filesystem
        // path, and it pins the hash kind only after that open succeeds.
        // Repository discovery still runs here: outside a repository, or in
        // a detached/migrating/corrupt linked worktree, doctor keeps the
        // shared `LBR-REPO-001` / `LBR-REPO-003` contract (including the
        // `libra init`, Git-conversion and worktree remedies) of every other
        // repository command.
        // MCP read tools observe the repository without upgrading it. The
        // read worker reports an outdated schema as LBR-AGENT-037.
        Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Mcp(_),
            ..
        }) => {
            let storage = utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo_hash_kind_without_schema_guard(
                storage,
            ))
        }
        Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Doctor(_),
            ..
        })
        | Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Daemon(_),
            ..
        }) => {
            utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::none())
        }
        Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Graph(graph_args),
            ..
        }) => {
            // W5-08: bare (non-JSON) `libra agent graph` is the removed
            // interactive entry. Skip repository preflight so the
            // handler's stable removal refusal is deterministic.
            if !structured_output {
                return Ok(CommandPreflight::none());
            }
            let storage = utils::util::try_get_storage_path(graph_args.repo.clone())
                .map_err(|error| repo_resolution_error(error, graph_args.repo.as_deref()))?;
            Ok(CommandPreflight::repo(storage))
        }
        // Managed cloud storage operations (`snapshot --repo`, `sync --managed --abort-upload-id`,
        // `restore --managed`, `delete`) either run outside any existing repository or read the
        // source repository strictly read-only without auto-migrating schema or mutating
        // self-managed `object_index`.
        Commands::Cloud(cloud_args) if !cloud_args.requires_repo() => Ok(CommandPreflight::none()),
        Commands::Cloud(cloud_args) if cloud_args.is_managed() => {
            // Managed snapshot/sync inspect `.libra/*` symlinks (including `.libra/libra.db`),
            // backend authority, and `core.objectformat` themselves so internal symlink
            // violations report `LBR-REPO-003` (`SOURCE_UNSUPPORTED`) consistently with
            // `--repo <path>` rather than failing earlier in generic backend preflight.
            utils::util::try_get_storage_path(None)
                .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::none())
        }
        _ => {
            let storage =
                utils::util::try_get_storage_path(None)
                    .map_err(|error| repo_resolution_error(error, None))?;
            Ok(CommandPreflight::repo(storage))
        }
    }
}

/// plan-20260714 Part C W0 (§C.11): which mutable state a command owns.
///
/// Every command declares one. The declaration is the *inventory guard* the
/// card requires, and it is enforced by the compiler rather than by a test:
/// [`command_scope`] matches exhaustively with no wildcard arm, so adding a
/// `Commands` variant without classifying it does not build. A test that
/// merely fails is weaker — it can be skipped, filtered out, or land on a
/// branch where the suite is not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandScope {
    /// Mutates repository-wide state only: refs, config, the object store,
    /// the worktree registry. Identical from any worktree, so a damaged
    /// worktree does not make it unsafe.
    Repository,
    /// Mutates THIS worktree's HEAD, index, or working files.
    Worktree,
    /// Both — the reason `pull`, `fetch` and `stash` cannot be classified as
    /// either one alone (§C.11).
    Composite,
    /// Reads only. Must stay available in a damaged worktree, because
    /// diagnosing the damage is what these commands are for.
    ReadOnly,
}

impl CommandScope {
    /// Does this scope write the CURRENT worktree's HEAD / index / files?
    fn mutates_worktree_state(self) -> bool {
        matches!(self, Self::Worktree | Self::Composite)
    }

    /// Can this scope publish a reference to an object — a ref row, an index
    /// entry, a sidecar, an agent-run manifest?
    ///
    /// Everything that is not read-only can. That is deliberately coarse:
    /// under-claiming here is what lets a deletion phase run concurrently
    /// with a publisher (§C.4.3 writer-vs-deleter), so the safe default for
    /// a new command is "yes".
    fn publishes_object_references(self) -> bool {
        !matches!(self, Self::ReadOnly)
    }
}

/// The scope inventory. See [`CommandScope`] — this match is deliberately
/// exhaustive, so a new command must declare its scope to compile.
fn command_scope(command: &Commands) -> CommandScope {
    use CommandScope::{Composite, ReadOnly, Repository, Worktree};
    match command {
        Commands::Config(args) if command::config::is_schema_doctor_request(args) => ReadOnly,
        Commands::ReadTree(args) if args.dry_run => ReadOnly,
        // ── Worktree: HEAD / index / working files of THIS worktree ───────
        Commands::Add(_)
        | Commands::Rm(_)
        | Commands::Mv(_)
        | Commands::Restore(_)
        | Commands::Clean(_)
        | Commands::Reset(_)
        | Commands::ReadTree(_)
        | Commands::UpdateIndex(_)
        | Commands::Hydrate(_)
        | Commands::Dirty(_)
        | Commands::Checkout(_)
        | Commands::Switch(_)
        | Commands::CheckoutIndex(_)
        | Commands::Mergetool(_)
        | Commands::MergeFile(_)
        | Commands::Apply(_)
        // rerere's MERGE_RR is worktree-local (the rr-cache stays shared).
        | Commands::Rerere(_) => Worktree,

        // ── Composite: repository refs AND this worktree's state ──────────
        Commands::Commit(_)
        | Commands::Merge(_)
        | Commands::Rebase(_)
        | Commands::CherryPick(_)
        | Commands::Revert(_)
        | Commands::Am(_)
        | Commands::Bisect(_)
        // §C.11 pins these three explicitly. `fetch` earns Composite because
        // FETCH_HEAD is worktree-local: run from a legacy shared-`.libra`
        // worktree it lands in MAIN's gitdir.
        | Commands::Pull(_)
        | Commands::Fetch(_) => Composite,

        // `stash list/show` only inspect the shared stash namespace; they
        // must not acquire a writer boundary or create operation-log state.
        Commands::Stash(Stash::List) | Commands::Stash(Stash::Show { .. }) => ReadOnly,
        Commands::Memory(_) => ReadOnly,
        Commands::Stash(_)
        // These run tools that edit the working tree.
        | Commands::Automation(_)
        | Commands::Sandbox(_) => Composite,

        // ── Advisory stores: only their MUTATING subcommands ──────────────
        Commands::SparseView(args) => {
            if matches!(
                args.command,
                command::sparse_view::SparseViewCommand::List
                    | command::sparse_view::SparseViewCommand::Status
            ) {
                ReadOnly
            } else {
                Worktree
            }
        }
        Commands::SparseCheckout(args) => {
            if matches!(
                args.command,
                command::sparse_checkout::SparseCheckoutSubcommand::List
                    | command::sparse_checkout::SparseCheckoutSubcommand::CheckRules(_)
            ) {
                ReadOnly
            } else {
                Worktree
            }
        }
        Commands::CommitGraph(args) => {
            if matches!(
                args.command,
                command::commit_graph::CommitGraphSubcommand::Verify(_)
            ) {
                ReadOnly
            } else {
                Repository
            }
        }
        Commands::Layer(args) => {
            if matches!(
                args.command,
                command::layer::LayerCommand::List | command::layer::LayerCommand::Status
            ) {
                ReadOnly
            } else {
                Worktree
            }
        }
        // Identity variables are pure reads.
        Commands::Var(_) => ReadOnly,
        // The write form moves this worktree's HEAD directly.
        Commands::SymbolicRef(args) => {
            if args.target.is_some() {
                Worktree
            } else {
                ReadOnly
            }
        }
        // Non-dry-run restore rewrites HEAD/index/worktree from a snapshot.
        Commands::Op(args) => {
            if matches!(
                &args.command,
                command::op::OpCommand::Restore { dry_run: false, .. }
            ) {
                Composite
            } else {
                ReadOnly
            }
        }
        // `worktree` manages the REGISTRY, not this worktree's HEAD/index —
        // and `repair` is the documented recovery route out of a damaged
        // identity, so it must never be gated behind a healthy one.
        Commands::Worktree(args) => match &args.command {
            command::worktree::WorktreeSubcommand::List { .. } => ReadOnly,
            // `doctor` without a mutating flag is STRICTLY read-only (§C.11
            // W0, Codex R15/R16): the repository — database, registry, lease
            // state and FILESYSTEM — must be unchanged across a default
            // invocation. Classifying it as a writer made the generic shared
            // hold create `.libra/maintenance.lock`, which is a filesystem
            // change, in the one command whose contract forbids any.
            command::worktree::WorktreeSubcommand::Doctor {
                adopt_capture_session: None,
                adopt_info_to: None,
                clear_common_info: false,
                ..
            } => ReadOnly,
            // An UNCONFIRMED mutating doctor action is refused before any
            // side effect (same contract as unconfirmed repair below).
            command::worktree::WorktreeSubcommand::Doctor { confirm: false, .. } => ReadOnly,
            // A CONFIRMED doctor mutation (capture-scope adoption, info-file
            // adoption/clearing) writes — it takes the writer path like any
            // other mutating repair action.
            command::worktree::WorktreeSubcommand::Doctor { .. } => Repository,
            // The `--migrate-layout --dry-run` preview publishes nothing
            // (§C.11 W0, Codex R21): it is documented as read-only end to
            // end, so it must not take the shared maintenance hold either —
            // the hold CREATES `.libra/maintenance.lock` when absent, which
            // is a filesystem write on the repository being previewed.
            command::worktree::WorktreeSubcommand::Repair {
                migrate_layout,
                index_paths,
                dry_run: true,
                ..
            } if *migrate_layout || *index_paths => ReadOnly,
            // An UNCONFIRMED mutating repair is refused before any side
            // effect (Codex R21): the refusal is documented as byte-for-byte
            // side-effect free, and the lock-file creation the shared hold
            // performs is a side effect.
            command::worktree::WorktreeSubcommand::Repair { .. }
                if repair_invocation_refused_without_confirmation(&args.command) =>
            {
                ReadOnly
            }
            _ => Repository,
        },
        Commands::Submodule(args) => match &args.command {
            None
            | Some(
                command::submodule::SubmoduleSubcommand::Status(_)
                | command::submodule::SubmoduleSubcommand::Summary(_),
            ) => ReadOnly,
            Some(
                command::submodule::SubmoduleSubcommand::Init(_)
                | command::submodule::SubmoduleSubcommand::Sync(_)
                | command::submodule::SubmoduleSubcommand::SetUrl(_)
                | command::submodule::SubmoduleSubcommand::SetBranch(_),
            ) => Repository,
            _ => Composite,
        },

        Commands::Prune(args) if args.dry_run => ReadOnly,

        // ── Repository: refs, config, object store, registries ────────────
        Commands::Init(_)
        | Commands::Clone(_)
        | Commands::Config(_)
        | Commands::Branch(_)
        | Commands::Tag(_)
        | Commands::UpdateRef(_)
        | Commands::Reflog(_)
        | Commands::Notes(_)
        | Commands::Replace(_)
        | Commands::Remote(_)
        | Commands::Push(_)
        | Commands::Repack(_)
        | Commands::PackRefs(_)
        | Commands::Maintenance(_)
        | Commands::Gc(_)
        | Commands::Prune(_)
        | Commands::Fsck(_)
        | Commands::Cache(_)
        | Commands::File(_)
        | Commands::Alternates(_)
        | Commands::Metadata(_)
        | Commands::Revision(_)
        | Commands::Hooks(_)
        | Commands::Service(_)
        | Commands::Lfs(_)
        | Commands::Deps(_)
        | Commands::Auth(_)
        | Commands::Login(_)
        | Commands::Logout(_)
        | Commands::Credential(_)
        | Commands::HashObject(_)
        | Commands::WriteTree(_)
        | Commands::Mktree(_)
        | Commands::Mktag(_)
        | Commands::CommitTree(_)
        | Commands::FastImport(_)
        | Commands::IndexPack(_)
        | Commands::PackObjects(_)
        | Commands::MultiPackIndex(_)
        | Commands::ReceivePack(_)
        | Commands::Bundle(_) => Repository,
        Commands::MergeTree(args) => {
            if args.trivial_merge {
                ReadOnly
            } else {
                Repository
            }
        }
        Commands::Cloud(args) => {
            if args.is_managed() {
                ReadOnly
            } else {
                Repository
            }
        }
        // The agent surface keeps its state in the repository database. The
        // parts that DO edit files go through `code` / task worktrees, which
        // take a workspace lease of their own; `agent`, `review` and
        // `investigate` must stay usable for diagnosis in a damaged worktree.
        | Commands::Agent(_)
        | Commands::Review(_)
        | Commands::Investigate(_) => Repository,
        #[cfg(feature = "fastcdc")]
        Commands::Media(_) => Repository,

        // ── ReadOnly ──────────────────────────────────────────────────────
        Commands::Status(_)
        | Commands::Log(_)
        | Commands::Logfile(_)
        | Commands::Ui(_)
        | Commands::Upgrade(_)
        | Commands::LsFiles(_)
        | Commands::LsTree(_)
        | Commands::LsRemote(_)
        | Commands::UploadPack(_)
        | Commands::ShowRef(_)
        | Commands::ShowBranch(_)
        | Commands::ForEachRef(_)
        | Commands::RevParse(_)
        | Commands::RevList(_)
        | Commands::Diff(_)
        | Commands::RangeDiff(_)
        | Commands::DiffTree(_)
        | Commands::DiffIndex(_)
        | Commands::DiffFiles(_)
        | Commands::DiffPairs(_)
        | Commands::MergeBase(_)
        | Commands::FmtMergeMsg(_)
        | Commands::Grep(_)
        | Commands::Blame(_)
        | Commands::Describe(_)
        | Commands::NameRev(_)
        | Commands::Show(_)
        | Commands::Shortlog(_)
        | Commands::CatFile(_)
        | Commands::CheckIgnore(_)
        | Commands::CheckAttr(_)
        | Commands::CheckMailmap(_)
        | Commands::FastExport(_)
        | Commands::Archive(_)
        | Commands::FormatPatch(_)
        | Commands::Mailinfo(_)
        | Commands::VerifyCommit(_)
        | Commands::VerifyPack(_)
        | Commands::CountObjects(_)
        | Commands::Completions(_)
        | Commands::Version(_)
        | Commands::Open(_)
        | Commands::Mega2(_)
        | Commands::Whoami(_) => ReadOnly,
    }
}

/// The worktree-STATE mutation surface (W3-s3 §C.6.1): commands that move
/// HEAD, rewrite the index, or restructure the working tree of the CURRENT
/// worktree. Repository-scoped writers (branch/tag/remote/config/push, object
/// plumbing) stay allowed in a legacy-symlink worktree — they behave
/// identically from any scope.
fn command_mutates_worktree_state(command: &Commands) -> bool {
    command_scope(command).mutates_worktree_state()
}

/// Map the already-exhaustive CLI scope census onto the operation-log v2
/// mutation classes. `command_scope` remains the authority for coverage: a
/// newly added `Commands` variant must still be classified there before this
/// adapter can compile and run.
async fn operation_class_for_command(
    command: &Commands,
    output_quiet: bool,
) -> crate::internal::operation::MutationClass {
    use crate::internal::operation::MutationClass;
    // Global repair owns its SQLite boundary and never acquires Repository
    // resources. Keep the repository-scope census read-only, but classify its
    // explicit global mutation accurately before the generic scope mapping.
    if matches!(command, Commands::Config(args) if command::config::is_schema_repair_request(args))
    {
        return MutationClass::LibraStateMutation;
    }
    // `mega2 browser` keeps `CommandScope::ReadOnly` (it reads no repository
    // state and works outside a repository) but can create remote directories
    // through the TUI after confirmation or through a non-interactive write
    // flag. Classify the external write explicitly before the generic mapping.
    if matches!(command, Commands::Mega2(_)) {
        return MutationClass::ExternalOrUnknown;
    }
    // `commit --dry-run`, `--porcelain`, `--short`, and `--long` are previews:
    // the command deliberately uses ephemeral blob/cache state and promises not
    // to publish an operation or durable snapshot of its own.
    if matches!(
        command,
        Commands::Commit(args) if args.dry_run || args.porcelain || args.short || args.long
    ) {
        return MutationClass::ReadOnly;
    }
    if matches!(command, Commands::Merge(args) if args.dry_run) {
        return MutationClass::ReadOnly;
    }
    if matches!(
        command,
        Commands::MergeTree(args) if args.quiet || output_quiet
    ) {
        return MutationClass::ReadOnly;
    }
    // M554-12: `merge-file -p`/`--stdout` and read-only `--object-id` slices do
    // not mutate the working tree or repository refs; keep them ReadOnly so the
    // central operation boundary does not write snapshot blobs into `.libra/objects`.
    if matches!(
        command,
        Commands::MergeFile(args) if args.stdout || args.object_id
    ) {
        return MutationClass::ReadOnly;
    }
    // ADR-CO-05 (#483): preview invocations must not publish Operation Log
    // snapshot objects. `command_scope` stays unchanged, so the maintenance
    // lock and legacy-symlink worktree refusal still follow the scope census.
    if matches!(
        command,
        Commands::Add(command::add::AddArgs { dry_run: true, .. })
            | Commands::Rm(command::remove::RemoveArgs { dry_run: true, .. })
            | Commands::Clean(command::clean::CleanArgs { dry_run: true, .. })
            | Commands::Mv(command::mv::MvArgs { dry_run: true, .. })
            | Commands::ReadTree(command::read_tree::ReadTreeArgs { dry_run: true, .. })
            | Commands::Prune(command::prune::PruneArgs { dry_run: true, .. })
    ) {
        return MutationClass::ReadOnly;
    }
    if matches!(
        command,
        Commands::Alternates(command::alternates::AlternatesArgs {
            command: command::alternates::AlternatesCommand::Prune { dry_run: true, .. },
            ..
        }) | Commands::Cache(command::cache::CacheArgs {
            command: command::cache::CacheCommand::Evict { dry_run: true, .. },
            ..
        })
    ) {
        return MutationClass::ReadOnly;
    }
    if matches!(command_scope(command), CommandScope::ReadOnly) {
        return MutationClass::ReadOnly;
    }
    // These surfaces either have their own durable boundary or are pure
    // inspection when the parsed subcommand says so.  In particular, a
    // read-only hash-object must remain usable from a library/test binary
    // where the killable CLI worker is intentionally unavailable.
    if matches!(command, Commands::Fsck(_))
        || matches!(command, Commands::HashObject(args) if !args.write)
        || matches!(
            command,
            Commands::Cloud(command::cloud::CloudArgs {
                // `cloud sync` exports already-indexed local objects and metadata
                // to Cloudflare without mutating the worktree, index, or refs.
                // Wrapping it in Operation Log v2 would write 3 fresh unsynced
                // snapshot blobs into `object_index` on every run, breaking
                // repeat-sync idempotency and leaking snapshot objects to R2/D1.
                // Managed storage subcommands are likewise read-only on the source repo.
                command: command::cloud::CloudCommand::Status(_)
                    | command::cloud::CloudCommand::Sync(_)
                    | command::cloud::CloudCommand::Snapshot(_),
            })
        )
        || matches!(command, Commands::Cloud(args) if args.is_managed())
        || matches!(
            command,
            Commands::Cache(command::cache::CacheArgs {
                command: command::cache::CacheCommand::Info,
            })
        )
    {
        return MutationClass::ReadOnly;
    }
    match command {
        Commands::Config(args) if config_command_is_read_only(args) => MutationClass::ReadOnly,
        // ADR-BRL-01 / #574: branch list / show-current / filter queries and
        // idempotent `-u` share `BranchMode` with `run_branch`.
        Commands::Branch(args) if command::branch::branch_is_read_only_query(args).await => {
            MutationClass::ReadOnly
        }
        // ADR-BRL-01 / #574 BRL-02: tag/remote/reflog/notes query forms share
        // each command module's dispatch predicate. `command_scope` stays
        // Repository.
        Commands::Tag(args) if command::tag::tag_is_read_only_query(args) => {
            MutationClass::ReadOnly
        }
        Commands::Remote(args) if command::remote::remote_is_read_only_query(args) => {
            MutationClass::ReadOnly
        }
        Commands::Reflog(args) if command::reflog::reflog_is_read_only_query(args) => {
            MutationClass::ReadOnly
        }
        Commands::Notes(args) if command::notes::notes_is_read_only_query(args) => {
            MutationClass::ReadOnly
        }
        Commands::Lfs(cmd) if command::lfs::lfs_is_read_only_query(cmd) => MutationClass::ReadOnly,
        Commands::Agent(args) if agent_command_is_read_only(args) => MutationClass::ReadOnly,
        Commands::Merge(_)
        | Commands::Rebase(_)
        | Commands::CherryPick(_)
        | Commands::Revert(_)
        | Commands::Am(_)
        | Commands::Bisect(_) => MutationClass::SequencerMutation,
        Commands::Worktree(_) | Commands::SparseView(_) | Commands::Layer(_) => {
            MutationClass::LibraStateMutation
        }
        Commands::Dirty(args) if args.list => MutationClass::ReadOnly,
        Commands::Reset(args) if args.recover && args.list => MutationClass::ReadOnly,
        Commands::Dirty(_) => MutationClass::LibraStateMutation,
        Commands::Automation(args) => match args.command {
            command::automation::AutomationSubcommand::List
            | command::automation::AutomationSubcommand::History { .. } => MutationClass::ReadOnly,
            command::automation::AutomationSubcommand::Run { live: true, .. } => {
                MutationClass::ExternalOrUnknown
            }
            command::automation::AutomationSubcommand::Run { .. } => {
                MutationClass::LibraStateMutation
            }
        },
        Commands::Agent(_) | Commands::Review(_) | Commands::Investigate(_) => {
            MutationClass::LibraStateMutation
        }
        Commands::Submodule(command::submodule::SubmoduleArgs {
            command: Some(command::submodule::SubmoduleSubcommand::Foreach(_)),
            ..
        }) => MutationClass::ExternalOrUnknown,
        _ => match command_scope(command) {
            CommandScope::ReadOnly => MutationClass::ReadOnly,
            CommandScope::Worktree => MutationClass::WorkspaceMutation,
            CommandScope::Repository | CommandScope::Composite => MutationClass::RepoMutation,
        },
    }
}

/// Commands with a pre-existing operation boundary must not be wrapped a
/// second time by the CLI adapter. The Agent gateway and these command-owned
/// paths already own their operation transaction; nesting a boundary would
/// take two leases and can deadlock a command that invokes another operation.
fn command_has_existing_operation_boundary(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Op(_)
            | Commands::Config(_)
            | Commands::Repack(_)
            | Commands::PackRefs(_)
            | Commands::CommitGraph(_)
            | Commands::Maintenance(_)
            | Commands::Gc(_)
            | Commands::Prune(_)
            | Commands::File(_)
            | Commands::HashObject(_)
            | Commands::IndexPack(_)
            | Commands::Bundle(command::bundle::BundleArgs {
                command: command::bundle::BundleSubcommand::Unbundle { .. },
            })
            | Commands::ReceivePack(_)
            | Commands::Service(_)
            | Commands::Agent(_)
            | Commands::Review(_)
            | Commands::Investigate(_)
            // `cloud restore` replaces `libra.repoid` with the cloud repository's
            // UUID and may switch `core.objectformat` on a freshly initialized
            // repository; wrapping it in the central operation boundary would
            // record pre-restore snapshots under the throwaway init UUID/format.
            | Commands::Cloud(command::cloud::CloudArgs {
                command: command::cloud::CloudCommand::Restore(_),
            })
            | Commands::Reset(command::reset::ResetArgs { recover: true, .. })
            // `read-tree` acquires its own worktree `ScopeLease` in `execute_safe`
            // without running `WorkspaceSnapshotter::capture`, which would otherwise
            // write a tree object for the working tree before `read-tree` inspects a
            // corrupt/missing tree-ish.
            | Commands::ReadTree(_)
    ) || matches!(
        command,
        Commands::Worktree(command::worktree::WorktreeArgs {
            command: command::worktree::WorktreeSubcommand::Remove {
                delete_dir: true,
                ..
            } | command::worktree::WorktreeSubcommand::Move { .. },
        })
    )
}

/// Exhaustive reset-recovery guard classification (ADR-WC-02 §5 / WC-11b).
///
/// Deliberately omits any `_ =>` catch-all on `Commands` so adding a new CLI
/// command variant fails compilation until its guard policy is explicitly
/// decided.
async fn command_blocked_by_reset_recovery(command: &Commands) -> bool {
    match command {
        // ── Reset: normal modes blocked; `--recover` entries allowed ──────
        Commands::Reset(args) => !args.recover,

        // ── Status: always blocked while recovery is unfinished ───────────
        Commands::Status(_) => true,

        // ── Worktree mutations (dry-run previews allowed) ─────────────────
        Commands::Add(args) => !args.dry_run,
        Commands::Rm(args) => !args.dry_run,
        Commands::Mv(args) => !args.dry_run,
        Commands::Clean(args) => !args.dry_run,
        Commands::ReadTree(args) => !args.dry_run,
        Commands::Restore(_)
        | Commands::Checkout(_)
        | Commands::CheckoutIndex(_)
        | Commands::Switch(_)
        | Commands::Apply(_)
        | Commands::UpdateIndex(_)
        | Commands::Hydrate(_)
        | Commands::Mergetool(_)
        | Commands::Rerere(_)
        | Commands::MergeFile(_) => true,

        Commands::Dirty(args) => !args.list,
        Commands::SparseView(args) => !matches!(
            args.command,
            command::sparse_view::SparseViewCommand::List
                | command::sparse_view::SparseViewCommand::Status
        ),
        Commands::SparseCheckout(args) => !matches!(
            args.command,
            command::sparse_checkout::SparseCheckoutSubcommand::List
                | command::sparse_checkout::SparseCheckoutSubcommand::CheckRules(_)
        ),
        Commands::Layer(args) => !matches!(
            args.command,
            command::layer::LayerCommand::List | command::layer::LayerCommand::Status
        ),
        Commands::SymbolicRef(args) => args.target.is_some(),

        // ── Composite / sequencer / remote sync ───────────────────────────
        Commands::Commit(args) => !(args.dry_run || args.porcelain || args.short || args.long),
        Commands::Merge(args) => !args.dry_run,
        Commands::Rebase(_) | Commands::CherryPick(_) | Commands::Revert(_) | Commands::Am(_) => {
            true
        }
        Commands::Bisect(sub) => !matches!(
            sub,
            Bisect::Log | Bisect::View { .. } | Bisect::Terms { .. }
        ),
        Commands::Fetch(_) | Commands::Pull(_) => true,
        Commands::Stash(sub) => !matches!(sub, Stash::List | Stash::Show { .. }),
        Commands::Automation(args) => !matches!(
            args.command,
            command::automation::AutomationSubcommand::List
                | command::automation::AutomationSubcommand::History { .. }
        ),
        Commands::Sandbox(_) => true,

        // ── Repository refs / plumbing / storage ──────────────────────────
        Commands::Branch(args) => !command::branch::branch_is_read_only_query(args).await,
        Commands::Tag(args) => !command::tag::tag_is_read_only_query(args),
        Commands::Remote(args) => !command::remote::remote_is_read_only_query(args),
        Commands::Reflog(args) => !command::reflog::reflog_is_read_only_query(args),
        Commands::Notes(args) => !command::notes::notes_is_read_only_query(args),
        Commands::UpdateRef(_)
        | Commands::Replace(_)
        | Commands::Push(_)
        | Commands::FastImport(_)
        | Commands::WriteTree(_)
        | Commands::Mktree(_)
        | Commands::Mktag(_)
        | Commands::CommitTree(_)
        | Commands::PackObjects(_)
        | Commands::MultiPackIndex(_)
        | Commands::Bundle(_)
        | Commands::Lfs(_)
        | Commands::Deps(_)
        | Commands::Metadata(_)
        | Commands::Revision(_) => true,
        #[cfg(feature = "fastcdc")]
        Commands::Media(_) => true,
        Commands::Alternates(args) => !matches!(
            args.command,
            command::alternates::AlternatesCommand::Prune { dry_run: true, .. }
        ),
        Commands::Cache(args) => !matches!(
            args.command,
            command::cache::CacheCommand::Info
                | command::cache::CacheCommand::Evict { dry_run: true, .. }
        ),

        // ── Self-bounded commands (excluded from central run_with_operation) ──
        Commands::Op(args) => !matches!(
            &args.command,
            command::op::OpCommand::Log { .. }
                | command::op::OpCommand::Show { .. }
                | command::op::OpCommand::Doctor { fix: false, .. }
                | command::op::OpCommand::Reconcile { dry_run: true }
                | command::op::OpCommand::Restore { dry_run: true, .. }
                | command::op::OpCommand::Undo { dry_run: true, .. }
                | command::op::OpCommand::Redo { dry_run: true, .. }
                | command::op::OpCommand::Revert { dry_run: true, .. }
        ),
        Commands::Worktree(args) => match &args.command {
            command::worktree::WorktreeSubcommand::List { .. } => false,
            command::worktree::WorktreeSubcommand::Doctor {
                adopt_capture_session: None,
                adopt_info_to: None,
                clear_common_info: false,
                ..
            } => false,
            command::worktree::WorktreeSubcommand::Doctor { confirm: false, .. } => false,
            command::worktree::WorktreeSubcommand::Doctor { .. } => true,
            command::worktree::WorktreeSubcommand::Repair {
                migrate_layout,
                index_paths,
                dry_run: true,
                ..
            } if *migrate_layout || *index_paths => false,
            command::worktree::WorktreeSubcommand::Repair { .. }
                if repair_invocation_refused_without_confirmation(&args.command) =>
            {
                false
            }
            command::worktree::WorktreeSubcommand::Repair { .. }
            | command::worktree::WorktreeSubcommand::Add { .. }
            | command::worktree::WorktreeSubcommand::Lock { .. }
            | command::worktree::WorktreeSubcommand::Unlock { .. }
            | command::worktree::WorktreeSubcommand::Move { .. }
            | command::worktree::WorktreeSubcommand::Prune
            | command::worktree::WorktreeSubcommand::Remove { .. } => true,
            #[cfg(unix)]
            command::worktree::WorktreeSubcommand::Umount { .. } => true,
        },
        Commands::Submodule(args) => !matches!(
            &args.command,
            None | Some(
                command::submodule::SubmoduleSubcommand::Status(_)
                    | command::submodule::SubmoduleSubcommand::Summary(_)
            )
        ),
        Commands::Config(args) => !config_command_is_read_only(args),
        Commands::HashObject(args) => args.write,
        Commands::Prune(args) => !args.dry_run,
        Commands::IndexPack(_)
        | Commands::Gc(_)
        | Commands::Repack(_)
        | Commands::PackRefs(_)
        | Commands::Maintenance(_)
        | Commands::File(_) => true,
        Commands::MergeTree(args) => !args.trivial_merge,
        Commands::CommitGraph(args) => matches!(
            args.command,
            command::commit_graph::CommitGraphSubcommand::Write(_)
        ),
        Commands::Cloud(args) => {
            !args.is_managed()
                && !matches!(
                    args.command,
                    command::cloud::CloudCommand::Status(_)
                        | command::cloud::CloudCommand::Sync(_)
                        | command::cloud::CloudCommand::Snapshot(_)
                )
        }
        Commands::Service(args) => !matches!(
            args.command,
            command::service::ServiceCommand::Status | command::service::ServiceCommand::Events
        ),
        Commands::Agent(args) => {
            !agent_command_is_read_only(args)
                && !matches!(args.command, command::agent::AgentSubcommand::Hooks(_))
        }
        Commands::Review(_) | Commands::Investigate(_) => true,

        // ── Explicitly allowed diagnostics, hooks, global/out-of-repo & pure reads ──
        Commands::Hooks(_)
        | Commands::ReceivePack(_)
        | Commands::Fsck(_)
        | Commands::Init(_)
        | Commands::Clone(_)
        | Commands::Auth(_)
        | Commands::Login(_)
        | Commands::Logout(_)
        | Commands::Credential(_)
        | Commands::Log(_)
        | Commands::Logfile(_)
        | Commands::Ui(_)
        | Commands::Upgrade(_)
        | Commands::LsFiles(_)
        | Commands::LsTree(_)
        | Commands::LsRemote(_)
        | Commands::UploadPack(_)
        | Commands::ShowRef(_)
        | Commands::ShowBranch(_)
        | Commands::ForEachRef(_)
        | Commands::RevParse(_)
        | Commands::RevList(_)
        | Commands::Diff(_)
        | Commands::RangeDiff(_)
        | Commands::DiffTree(_)
        | Commands::DiffIndex(_)
        | Commands::DiffFiles(_)
        | Commands::DiffPairs(_)
        | Commands::MergeBase(_)
        | Commands::FmtMergeMsg(_)
        | Commands::Grep(_)
        | Commands::Blame(_)
        | Commands::Describe(_)
        | Commands::NameRev(_)
        | Commands::Show(_)
        | Commands::Shortlog(_)
        | Commands::CatFile(_)
        | Commands::CheckIgnore(_)
        | Commands::CheckAttr(_)
        | Commands::CheckMailmap(_)
        | Commands::FastExport(_)
        | Commands::Archive(_)
        | Commands::FormatPatch(_)
        | Commands::Mailinfo(_)
        | Commands::VerifyCommit(_)
        | Commands::VerifyPack(_)
        | Commands::CountObjects(_)
        | Commands::Completions(_)
        | Commands::Version(_)
        | Commands::Open(_)
        | Commands::Mega2(_)
        | Commands::Whoami(_)
        | Commands::Memory(_)
        | Commands::Var(_) => false,
    }
}

/// Fail-closed pre-dispatch guard for interrupted `reset --hard` recoveries
/// (ADR-WC-02 §1 / WC-11b).
async fn enforce_reset_recovery_guard(command: &Commands, gitdir: &Path) -> CliResult<()> {
    use crate::internal::worktree_io::recovery::{
        ResetRecoveryError, find_incomplete_reset_recovery, recovery_guard_bypassed_for_test,
    };

    if recovery_guard_bypassed_for_test() {
        return Ok(());
    }
    if !command_blocked_by_reset_recovery(command).await {
        return Ok(());
    }
    match find_incomplete_reset_recovery(gitdir) {
        Ok(None) => Ok(()),
        Ok(Some((op_id, manifest_path))) => Err(CliError::conflict(format!(
            "unfinished reset --hard recovery '{op_id}' blocks this command; run `libra reset --recover {op_id}` (manifest: '{}')",
            manifest_path.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
        .with_detail("operation_id", op_id)
        .with_detail("manifest_path", manifest_path.display().to_string())),
        Err(ResetRecoveryError::CorruptManifest { path, detail }) => Err(CliError::fatal(format!(
            "reset recovery manifest '{}' is corrupt: {detail}",
            path.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt)),
        Err(err) => Err(CliError::fatal(err.to_string())
            .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed)),
    }
}

/// Build metadata for commands that use the central v2 operation boundary.
/// Descriptions remain semantic and redacted: arbitrary argv is not persisted
/// because option values can contain paths or other user data.
async fn operation_metadata_for_command(
    command: &Commands,
    utf8_argv: &[String],
) -> crate::internal::operation::OperationMetaV2 {
    let command_name = if matches!(
        command,
        Commands::Revision(command::revision::RevisionArgs {
            command: command::revision::RevisionCommand::Import { .. },
        })
    ) {
        crate::internal::change::import::IMPORT_COMMAND.to_string()
    } else if matches!(command, Commands::Stash(Stash::Pop { .. })) {
        "stash pop".to_string()
    } else {
        utf8_argv
            .iter()
            .skip(1)
            .find(|argument| !argument.starts_with('-'))
            .cloned()
            .unwrap_or_else(|| "unknown".to_string())
    };
    let description = match command {
        Commands::Branch(args) => {
            if let Some(name) = &args.new_branch {
                format!("create branch {name}")
            } else if let Some(name) = &args.delete {
                format!("delete branch {name}")
            } else if let Some(name) = &args.delete_safe {
                format!("delete branch {name}")
            } else if !args.delete_merged.is_empty() {
                format!("delete merged branches ({})", args.delete_merged.join(", "))
            } else if !args.rename.is_empty() {
                let parts: Vec<&str> = args
                    .rename
                    .iter()
                    .map(String::as_str)
                    .filter(|s| *s != command::branch::RENAME_FLAG_SENTINEL)
                    .collect();
                if parts.is_empty() {
                    "rename branch".to_string()
                } else {
                    format!("rename branch {}", parts.join(" -> "))
                }
            } else if !args.rename_force.is_empty() {
                let parts: Vec<&str> = args
                    .rename_force
                    .iter()
                    .map(String::as_str)
                    .filter(|s| *s != command::branch::RENAME_FLAG_SENTINEL)
                    .collect();
                if parts.is_empty() {
                    "rename branch".to_string()
                } else {
                    format!("rename branch {}", parts.join(" -> "))
                }
            } else if !args.copy.is_empty() {
                format!("copy branch {}", args.copy.join(" -> "))
            } else if !args.copy_force.is_empty() {
                format!("copy branch {}", args.copy_force.join(" -> "))
            } else if let Some(command::branch::BranchSubcommand::Reset(reset)) = &args.subcommand {
                format!("reset branch {}", reset.branch)
            } else {
                format!("{command_name} mutation")
            }
        }
        Commands::Stash(Stash::Pop { .. }) => "stash pop mutation".to_string(),
        Commands::Submodule(args) => match &args.command {
            Some(command::submodule::SubmoduleSubcommand::Add(_)) => {
                "submodule add mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Init(_)) => {
                "submodule init mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Update(_)) => {
                "submodule update mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Deinit(_)) => {
                "submodule deinit mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Foreach(_)) => {
                "submodule foreach".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Sync(_)) => {
                "submodule sync mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::SetUrl(_)) => {
                "submodule set-url mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::SetBranch(_)) => {
                "submodule set-branch mutation".to_string()
            }
            Some(command::submodule::SubmoduleSubcommand::Absorbgitdirs(_)) => {
                "submodule absorbgitdirs mutation".to_string()
            }
            None
            | Some(
                command::submodule::SubmoduleSubcommand::Status(_)
                | command::submodule::SubmoduleSubcommand::Summary(_),
            ) => "submodule mutation".to_string(),
        },
        _ => format!("{command_name} mutation"),
    };
    // A successful import must verify this exact digest again before writing.
    // Read/parse failures leave no digest, so the command fails closed.
    let args_digest = match command {
        Commands::Revision(command::revision::RevisionArgs {
            command: command::revision::RevisionCommand::Import { manifest },
        }) => crate::internal::change::import::read_manifest(manifest)
            .map(|(_, digest)| digest)
            .ok(),
        _ => None,
    };
    crate::internal::operation::OperationMetaV2 {
        args_digest,
        command_name: Some(command_name),
        description: Some(description),
        actor: Some(operation_actor_for_metadata().await),
        ..Default::default()
    }
}

/// Resolve the configured actor without making a metadata lookup failure hide
/// the command result. The fallback is stable and contains no host identity.
async fn operation_actor_for_metadata() -> String {
    let has_repository = match crate::internal::worktree_scope::RequestScope::try_resolve(
        utils::util::cur_dir(),
    ) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(error) => {
            tracing::debug!(error = %error, "operation actor scope lookup failed; using fallback");
            false
        }
    };
    if !has_repository {
        return env::var("LIBRA_ACTOR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "libra-user".to_string());
    }
    match ConfigKv::get("user.name").await {
        Ok(Some(entry)) if !entry.value.trim().is_empty() => entry.value,
        Ok(_) => env::var("LIBRA_ACTOR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "libra-user".to_string()),
        Err(error) => {
            tracing::debug!(error = %error, "operation actor config lookup failed; using fallback");
            env::var("LIBRA_ACTOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "libra-user".to_string())
        }
    }
}

fn config_command_is_read_only(args: &command::config::ConfigArgs) -> bool {
    (command::config::is_schema_doctor_request(args)
        && !command::config::is_schema_repair_request(args))
        || args.get
        || args.get_all
        || args.list
        || args.get_regexp
        || args.show_origin
        || command::config::is_bare_key_default_read(args)
        || matches!(
            &args.command,
            Some(
                command::config::ConfigCommand::Get { .. }
                    | command::config::ConfigCommand::List { .. }
                    | command::config::ConfigCommand::Path
                    | command::config::ConfigCommand::Edit
            )
        )
}

fn agent_command_is_read_only(args: &command::agent::AgentArgs) -> bool {
    matches!(
        &args.command,
        command::agent::AgentSubcommand::Status(_)
            | command::agent::AgentSubcommand::List(_)
            | command::agent::AgentSubcommand::Graph(_)
            | command::agent::AgentSubcommand::Skill(_)
            | command::agent::AgentSubcommand::Workspace(_)
    )
}

/// Does this command hold the SHARED maintenance lock for its whole run
/// (plan-20260714 §C.4.3 writer-vs-deleter)?
///
/// Every non-read-only command does, EXCEPT the deletion family itself:
/// `gc`/`prune`, `repack -d`, `cache evict` and `file obliterate` take the
/// same lock EXCLUSIVELY around the phase that unlinks payloads, so taking
/// it shared here first would only make them wait on themselves.
fn command_holds_shared_maintenance_lock(command: &Commands) -> bool {
    // The deletion family takes the lock itself, in the mode each phase
    // needs — `maintenance` per task, `repack` shared for its pack write and
    // exclusive for `-d`, `cache evict` / `file obliterate` / `agent clean`
    // exclusive. A command-level shared hold here would be a hold they could
    // not upgrade, so they would defer against themselves forever.
    if matches!(
        command,
        Commands::Maintenance(_)
            | Commands::Repack(_)
            | Commands::PackRefs(_)
            | Commands::CommitGraph(_)
            | Commands::Gc(_)
            | Commands::Prune(_)
            | Commands::Cache(_)
            | Commands::File(_)
    ) {
        return false;
    }
    // Long-running commands and sessions are excluded on purpose (§C.10: no
    // ordinary command holds a maintenance lock for its lifetime). A `libra
    // code` session runs for hours; holding the lock across it would starve
    // every deletion phase, and — worse — a shell command the user approves
    // INSIDE that session cannot satisfy "wait for the other command to
    // finish", because the other command is its own parent.
    //
    // Excluding them opens no hole, because their in-process publications
    // are already covered by mechanisms that predate this lock:
    //
    // * VCS mutations from an agent go through `run_libra_vcs`, which spawns
    //   `libra` as a SUBPROCESS — the child
    //   takes the shared hold like any other command;
    // * an agent-run directory without a manifest fails the GC root walk
    //   closed at any age, so the objectize → finalize window of a review or
    //   investigate run cannot be pruned through;
    // * capture checkpoint writes publish under a traces-inflight marker,
    //   which defers destructive pruning for its (clamped) TTL.
    if matches!(
        command,
        Commands::Automation(_)
            | Commands::Sandbox(_)
            | Commands::Service(_)
            | Commands::Agent(_)
            | Commands::Review(_)
            | Commands::Investigate(_)
    ) {
        return false;
    }
    command_scope(command).publishes_object_references()
}

fn command_requires_complete_object_index(command: &Commands) -> bool {
    matches!(command, Commands::Cloud(args) if args.requires_complete_object_index())
        || matches!(
            command,
            Commands::Agent(command::agent::AgentArgs {
                command: command::agent::AgentSubcommand::Clean(args),
                ..
            }) if !args.dry_run
        )
}

const OBJECT_INDEX_REPAIR_NEXT_STEP: &str = "the next repository command will retry it, and strict sync plus destructive agent cleanup stay fail-closed until repair succeeds";

enum RepairPendingWarning<'a> {
    Partial { repaired: usize },
    Failed { error: &'a str },
}

fn format_repair_pending_warning(kind: RepairPendingWarning<'_>) -> String {
    match kind {
        RepairPendingWarning::Partial { repaired } => format!(
            "replayed {repaired} durable object-index repair marker(s), but more remain; {OBJECT_INDEX_REPAIR_NEXT_STEP}"
        ),
        RepairPendingWarning::Failed { error } => {
            format!(
                "durable object-index repair is still pending: {error}; {OBJECT_INDEX_REPAIR_NEXT_STEP}"
            )
        }
    }
}

async fn repair_pending_object_index_updates_before_command(
    storage: &Path,
    require_complete: bool,
) -> CliResult<()> {
    let db_path = storage.join(utils::util::DATABASE);
    let result = if require_complete {
        utils::client_storage::ClientStorage::repair_pending_object_index_updates(&db_path)
            .await
            .map(Some)
    } else {
        utils::client_storage::ClientStorage::repair_pending_object_index_updates_if_uncontended(
            &db_path,
        )
        .await
    };
    match result {
        Ok(None) => {
            // The generation lock is busy (ADR-OI-03 item 2 / M-WAIT W5): skip
            // this bounded replay without waiting and without a warning; the
            // next repository command retries.
            tracing::debug!("skipped object-index replay preflight: generation lock busy");
            Ok(())
        }
        Ok(Some(outcome)) if outcome.remaining && require_complete => Err(CliError::fatal(format!(
            "cannot run this operation while durable local object-index repair is pending: repaired {} marker(s), but more remain for a later bounded replay",
            outcome.repaired
        ))
        .with_stable_code(utils::error::StableErrorCode::IoWriteFailed)
        .with_hint("rerun the command until the bounded repair queue is empty; if it does not shrink, inspect the repository database and repair-marker directory.")),
        // Non-cloud repository commands do not pollute exit-0 stderr with
        // object-index repair drain notices; route them to debug tracing while
        // keeping `require_complete == true` (`cloud` / `agent clean`) fail-closed.
        Ok(Some(outcome)) if outcome.remaining && outcome.repaired > 0 => {
            tracing::debug!(
                repaired = outcome.repaired,
                "{}",
                format_repair_pending_warning(RepairPendingWarning::Partial {
                    repaired: outcome.repaired,
                })
            );
            Ok(())
        }
        Ok(Some(outcome)) if outcome.remaining => {
            tracing::debug!(
                repaired = outcome.repaired,
                "object-index repair queue still pending after a no-progress preflight"
            );
            Ok(())
        }
        Ok(Some(_)) => Ok(()),
        Err(error) if require_complete => Err(CliError::fatal(format!(
            "cannot run this operation while durable local object-index repair is pending: {error}"
        ))
        .with_stable_code(utils::error::StableErrorCode::IoWriteFailed)
        .with_hint("resolve the repository database or repair-marker error, then rerun the command.")),
        Err(error) => {
            tracing::debug!(
                "{}",
                format_repair_pending_warning(RepairPendingWarning::Failed { error: &error })
            );
            Ok(())
        }
    }
}

fn is_error_codes_help_topic(argv: &[std::ffi::OsString]) -> bool {
    let Some((index, _)) = find_subcommand_index(argv) else {
        return false;
    };
    if !matches!(argv.get(index).and_then(|arg| arg.to_str()), Some("help")) {
        return false;
    }
    if !matches!(
        argv.get(index + 1).and_then(|arg| arg.to_str()),
        Some("error-codes" | "errors")
    ) {
        return false;
    }
    index + 2 == argv.len()
}

fn print_error_codes_help() -> CliResult<()> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(ERROR_CODES_HELP.as_bytes())
        .map_err(|e| CliError::fatal(format!("failed to write error code help: {e}")))?;
    stdout
        .flush()
        .map_err(|e| CliError::fatal(format!("failed to flush error code help: {e}")))?;
    Ok(())
}

fn apply_global_runtime_flags(args: &Cli) -> CliResult<()> {
    // `--sync-data` forces object-write fsync on for this run, layering over the
    // `LIBRA_SYNC_DATA` env default. The flag can only turn it on; absence leaves
    // whatever the env initialised.
    if args.sync_data {
        utils::atomic_write::set_sync_data(true);
    }

    // Object read policy (lore.md §0.8): the `LIBRA_READ_POLICY` env var is the
    // baseline (auto/offline/local/remote); the `--offline` flag overrides it to
    // local-only. ALWAYS set it (resolving to Auto when nothing is requested) so
    // a reused process — UI adapters, tests — never inherits a stale policy. An
    // unrecognized env value is a hard error rather than a silent Auto fallback,
    // so a typo cannot quietly re-enable durable-tier reads.
    let read_policy = if args.offline {
        utils::read_policy::ReadPolicy::LocalOnly
    } else {
        utils::read_policy::read_policy_from_env().map_err(|_| {
            CliError::command_usage(
                "invalid LIBRA_READ_POLICY value; use auto, offline, local, or remote",
            )
            .with_stable_code(utils::error::StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
        })?
    };
    utils::read_policy::set_read_policy(read_policy);

    // Resource limits (lore.md §0.9): `--max-connections` flag wins over the
    // `LIBRA_MAX_CONNECTIONS` env baseline, else the default. Always set so a
    // reused process never inherits a stale limit; an invalid env value errors.
    let max_connections = match args.max_connections {
        Some(limit) => limit,
        None => utils::resource_limits::max_connections_from_env()
            .map_err(|_| {
                CliError::command_usage(
                    "invalid LIBRA_MAX_CONNECTIONS value; use a positive integer",
                )
                .with_stable_code(utils::error::StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
            })?
            .unwrap_or(utils::resource_limits::DEFAULT_MAX_CONNECTIONS),
    };
    utils::resource_limits::set_max_connections(max_connections);

    let (env_literal, invalid_literal) = utils::pathspec::literal_pathspecs_from_env();
    if invalid_literal.is_some() {
        crate::utils::error::emit_warning(
            "ignoring unrecognized GIT_LITERAL_PATHSPECS value".to_string(),
        );
    }
    let literal = if args.no_literal_pathspecs {
        false
    } else if args.literal_pathspecs {
        true
    } else {
        env_literal
    };
    utils::pathspec::set_literal_pathspecs(literal);

    Ok(())
}

async fn enforce_global_config_schema_policy(command: &Commands) -> CliResult<()> {
    if matches!(command, Commands::RevList(args) if !args.exclude_hidden.is_empty())
        || matches!(command, Commands::Archive(args) if args.list)
    {
        return Ok(());
    }
    let issues = utils::client_storage::inspect_configuration_schema_issues().await;
    let Some(first_issue) = issues.first() else {
        return Ok(());
    };

    if utils::read_policy::read_policy() == utils::read_policy::ReadPolicy::LocalOnly {
        utils::client_storage::emit_global_config_schema_future_warning(
            first_issue,
            "--offline or LIBRA_READ_POLICY=offline/local requested; ignoring unsupported config defaults and continuing with local storage",
        );
        return Ok(());
    }

    if command_requires_global_storage_config(command) {
        let may_read_global = command_may_read_global_config(command).await;
        if let Some(issue) = issues.iter().find(|issue| {
            issue.issue.role == crate::internal::db::DatabaseRole::SystemConfig || may_read_global
        }) {
            return Err(global_config_schema_future_error(command, issue));
        }
    }

    let action = if command_requires_global_storage_config(command) {
        "process or repo-local configuration makes global storage config unnecessary; ignoring global config and continuing"
    } else {
        "command does not require remote config defaults; ignoring unsupported config and continuing"
    };
    utils::client_storage::emit_global_config_schema_future_warning(first_issue, action);
    Ok(())
}

async fn command_may_read_global_config(command: &Commands) -> bool {
    let storage_may_read_global =
        utils::client_storage::storage_config_resolution_may_read_global_config().await;
    if matches!(command, Commands::Cloud(args) if args.requires_global_storage_config()) {
        storage_may_read_global
            || utils::client_storage::env_resolution_may_read_global_config(
                CLOUD_GLOBAL_CONFIG_KEYS,
            )
            .await
    } else {
        storage_may_read_global
    }
}

fn command_requires_global_storage_config(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Pull(_) | Commands::Push(_) | Commands::Fetch(_) | Commands::Clone(_)
    ) || matches!(command, Commands::Cloud(args) if args.requires_global_storage_config())
}

fn command_name(command: &Commands) -> &'static str {
    match command {
        Commands::Pull(_) => "pull",
        Commands::Push(_) => "push",
        Commands::Fetch(_) => "fetch",
        Commands::Clone(_) => "clone",
        Commands::Cloud(_) => "cloud",
        _ => "command",
    }
}

fn global_config_schema_future_error(
    command: &Commands,
    future: &utils::client_storage::GlobalConfigSchemaFuture,
) -> CliError {
    let command_name = command_name(command);
    let required_config = if future.scope_name() == "global" {
        "global storage config"
    } else {
        "system config"
    };
    CliError::fatal(future.diagnostic_message(&format!(
        "`libra {command_name}` requires {required_config} to be trusted and was stopped before using local fallback"
    )))
    .with_stable_code(utils::error::StableErrorCode::ConfigSchemaFuture)
    .with_hint(format!(
        "install a newer Libra binary with: {}",
        utils::client_storage::INSTALL_NEWER_LIBRA_COMMAND
    ))
    .with_hint("use --offline or LIBRA_READ_POLICY=offline/local only when local-only object access is intended")
    .with_detail("command", command_name)
    .with_detail(
        "binary_path",
        utils::client_storage::GlobalConfigSchemaFuture::binary_path_display(),
    )
    .with_detail("binary_version", env!("CARGO_PKG_VERSION"))
    .with_detail("config_database", future.db_path.display().to_string())
    .with_detail("config_schema_version", future.current_version)
    .with_detail("config_scope", future.scope_name())
    .with_detail("schema_ledger", future.issue.ledger.table_name())
    .with_detail("schema_reason", future.issue.reason())
    .with_detail(
        "latest_supported_schema_version",
        future.latest_supported_display(),
    )
    .with_detail(
        "install_command",
        utils::client_storage::INSTALL_NEWER_LIBRA_COMMAND,
    )
}

/// Map a parsed command to the sequencer control action it performs, if any
/// (§C.9's enumeration). `None` for everything else, including a `cherry-pick`
/// or `rebase` invocation that is not a control action in this sense — a fresh
/// `cherry-pick <commit>` IS one (`Start`), because it can leave a sequence
/// behind.
#[cfg(test)]
async fn sequencer_control_for(
    command: &Commands,
) -> Option<crate::internal::sequencer::SequencerControl> {
    use crate::internal::sequencer::{SequenceKind, SequencerControl};

    match command {
        Commands::CherryPick(args) => Some(if args.continue_pick {
            SequencerControl::Continue(SequenceKind::CherryPick)
        } else if args.skip {
            SequencerControl::Skip(SequenceKind::CherryPick)
        } else if args.abort {
            SequencerControl::Abort(SequenceKind::CherryPick)
        } else if args.quit {
            SequencerControl::Quit(SequenceKind::CherryPick)
        } else {
            SequencerControl::Start(SequenceKind::CherryPick)
        }),
        Commands::Revert(args) => Some(if args.continue_revert {
            SequencerControl::Continue(SequenceKind::Revert)
        } else if args.skip {
            SequencerControl::Skip(SequenceKind::Revert)
        } else if args.abort {
            SequencerControl::Abort(SequenceKind::Revert)
        } else {
            SequencerControl::Start(SequenceKind::Revert)
        }),
        Commands::Rebase(args) => Some(if args.continue_rebase {
            SequencerControl::Continue(SequenceKind::Rebase)
        } else if args.skip {
            SequencerControl::Skip(SequenceKind::Rebase)
        } else if args.abort {
            SequencerControl::Abort(SequenceKind::Rebase)
        } else {
            SequencerControl::Start(SequenceKind::Rebase)
        }),
        Commands::Am(args) => Some(if args.continue_am || args.retry {
            SequencerControl::AmContinue
        } else if args.skip {
            SequencerControl::AmSkip
        } else if args.abort {
            SequencerControl::AmAbort
        } else {
            SequencerControl::AmStart
        }),
        // §C.9: a pull that REBASES runs a rebase in this worktree, so it must
        // hold the control slot for the whole command — the fetch and a
        // possible autostash happen before the rebase begins, and starting
        // them while another control owns the sequencer is how a pull ends up
        // rebasing on top of someone else's half-finished sequence. The mode
        // is resolved the way `pull` resolves it (flags, then
        // `branch.<name>.rebase`, then `pull.rebase`), because a configured
        // `pull.rebase = true` makes a bare `libra pull` one of these.
        Commands::Pull(args) => {
            // A MERGE-mode pull claims the slot too (W2 r7 #3): it fetches
            // and then drives the internal merge, and starting that while a
            // same-worktree merge/rebase control is active races its
            // state/index/worktree exactly as a bare `merge` would. A pull
            // that cannot RESOLVE a mode (detached HEAD, unreadable config)
            // claims nothing — the handler is about to refuse it, and a
            // claimed slot would persist a failed control operation for a
            // command that never touched the sequencer (r8 #4).
            return match command::pull::resolved_pull_mode(args).await {
                Some(true) => Some(SequencerControl::Start(SequenceKind::Rebase)),
                Some(false) => Some(SequencerControl::Start(SequenceKind::Merge)),
                None => None,
            };
        }
        // §C.9: merge's control actions enter the boundary too — `--continue`
        // and `--restart` reset this worktree and rewrite its sequencer state,
        // so they need the control slot, the declared scope and the operation
        // record for the same reasons every other control does.
        Commands::Merge(args) => {
            // `--dry-run` promises no writes, and the boundary PERSISTS an
            // operation row — so it must not take one.
            if args.dry_run {
                return None;
            }
            if args.continue_merge {
                Some(SequencerControl::Continue(SequenceKind::Merge))
            } else if args.restart {
                Some(SequencerControl::Restart(SequenceKind::Merge))
            } else if args.abort {
                Some(SequencerControl::Abort(SequenceKind::Merge))
            } else {
                Some(SequencerControl::Start(SequenceKind::Merge))
            }
        }
        Commands::Bisect(bisect) => Some(match bisect {
            Bisect::Start { .. } => SequencerControl::BisectStart,
            Bisect::Bad { .. } | Bisect::Good { .. } | Bisect::Term(_) => {
                SequencerControl::BisectMark
            }
            Bisect::Skip { .. } => SequencerControl::BisectSkip,
            Bisect::Reset { .. } => SequencerControl::BisectReset,
            Bisect::Run { .. } => SequencerControl::BisectRun,
            _ => return None,
        }),
        _ => None,
    }
}

/// §C.4.2 resolve-once: pin THIS invocation's worktree scope and workdir
/// before any handler runs, and RESTORE the previous pin when the returned
/// guard drops.
///
/// The cwd is not a scope carrier — `ChangeDirGuard` and anything that calls
/// `set_current_dir` move it mid-command — so a sequencer control that read
/// its state in worktree A could otherwise save it into whichever worktree the
/// cwd had become, erasing A's sequence. The guard matters for in-process
/// hosts: without it, one dispatch's pin would answer for every later library
/// call in the process.
/// Outside a repository there is NOTHING to pin: `clone` and `init` are the
/// commands that run there, and they create their target and step into it, so
/// a pin taken here would name a directory that is not a repository. There is
/// no probe here — `pin_request_scope` installs a pin only when every path
/// resolved, so an unpinnable invocation simply stays ambient, with the
/// pre-§C.4.2 behaviour and diagnostics. Probing first and pinning second
/// would be a TOCTOU: a `.libra` removed in between would install a pin whose
/// paths nothing could resolve.
fn command_uses_ambient_repository(command: &Commands) -> bool {
    if let Commands::LsRemote(command::ls_remote::LsRemoteArgs {
        repository: Some(repo),
        ..
    }) = command
        && (repo.contains("://")
            || repo.contains(':')
            || repo.starts_with('/')
            || repo.starts_with("./")
            || repo.starts_with("../")
            || Path::new(repo).exists())
    {
        return false;
    }
    !matches!(
        command,
        Commands::Clone(_)
            | Commands::UploadPack(_)
            | Commands::Completions(_)
            | Commands::Version(_)
            | Commands::Logfile(_)
            | Commands::Upgrade(_)
            | Commands::Auth(_)
            | Commands::Login(_)
            | Commands::Whoami(_)
            | Commands::Logout(_)
            | Commands::Mailinfo(_)
            | Commands::Sandbox(_)
            | Commands::Mega2(command::mega2::Mega2Args {
                command: command::mega2::Mega2Subcommand::Browser(_),
                ..
            })
            | Commands::Grep(command::grep::GrepArgs { no_index: true, .. })
            | Commands::Archive(command::archive::ArchiveArgs { list: true, .. })
            | Commands::MergeFile(command::merge_file::MergeFileArgs {
                object_id: false,
                ..
            })
            | Commands::Cache(command::cache::CacheArgs {
                command: command::cache::CacheCommand::Info,
                ..
            })
    )
}

fn pin_invocation_scope_for(
    workdir: std::path::PathBuf,
) -> CliResult<crate::internal::worktree_scope::ScopeOverrideGuard> {
    use crate::internal::worktree_scope::WorktreeScope;
    WorktreeScope::pin_request_scope_with_protection(workdir)
        .map_err(|error| repo_resolution_error(error, None))
}

fn prepare_cli_invocation_state() {
    utils::output::reset_warning_tracker();
    utils::client_storage::reset_global_config_schema_future_warning_for_invocation();
    crate::utils::attributes::set_cli_attr_source(None);
    // Pick up `LIBRA_SYNC_DATA` so atomic object writes fsync when requested
    // (lore.md §7.7; the `--sync-data` flag of §0.5 layers on top).
    utils::atomic_write::init_sync_data_from_env();
}

fn is_top_level_unknown_command(argv: &[std::ffi::OsString], err: &clap::Error) -> Option<String> {
    let (index, after_double_dash) = find_subcommand_index(argv)?;
    if let Some(ContextValue::String(cmd)) = err.get(ContextKind::InvalidSubcommand)
        && argv
            .get(index)
            .is_some_and(|arg| arg.to_str() == Some(cmd.as_str()))
    {
        return Some(cmd.to_string());
    }

    // `libra -- <declined-command> ...` places the token after `--` so clap
    // reports `UnknownArgument` instead of `InvalidSubcommand`. When no
    // earlier global flag failed value parsing, recognize intentionally
    // declined top-level commands here too (issue #552 A18).
    if after_double_dash
        && matches!(
            err.kind(),
            ErrorKind::InvalidSubcommand | ErrorKind::UnknownArgument
        )
        && let Some(cmd) = argv.get(index).and_then(|arg| arg.to_str())
        && lookup_declined_top_level_command(cmd).is_some()
    {
        return Some(cmd.to_string());
    }

    None
}

/// A top-level Git command intentionally declined outside the `Commands` enum
/// (ADR-SC-01 / D10, ADR-SM-01 / D1). Exact top-level matches become
/// `LBR-UNSUPPORTED-001` (default exit 128, `LIBRA_FINE_EXIT_CODES=1` exit 8)
/// without registering a `Commands` variant or emitting misleading
/// similar-subcommand suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclinedTopLevelCommand {
    pub command: &'static str,
    pub message: &'static str,
    pub hints: &'static [&'static str],
    pub docs_anchor: &'static str,
}

/// Centralized exact-match table for intentionally declined top-level commands
/// (ADR-SC-01).
pub const DECLINED_TOP_LEVEL_COMMANDS: &[DeclinedTopLevelCommand] = &[];

/// GIC-14 (#944 AC3): refuse worktree-required commands when global `--bare`
/// is active without an explicit `--work-tree` / `GIT_WORK_TREE` override,
/// before any command mutates HEAD, index, working tree, or `core.bare`.
fn enforce_global_bare_worktree_guard(
    command: &Commands,
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
    grep_resolution: &command::grep::argv::GrepArgvResolution,
) -> CliResult<()> {
    if !utils::util::global_bare_context_active() || utils::util::has_explicit_work_tree_override()
    {
        return Ok(());
    }
    if command_requires_work_tree(command, argv, root_cmd, grep_resolution) {
        return Err(CliError::fatal("this operation must be run in a work tree")
            .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid));
    }
    Ok(())
}

/// Exhaustive Git `NEED_WORK_TREE` classification for global `--bare` preflight.
fn command_requires_work_tree(
    command: &Commands,
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
    grep_resolution: &command::grep::argv::GrepArgvResolution,
) -> bool {
    match command {
        Commands::Status(_)
        | Commands::Add(_)
        | Commands::Commit(_)
        | Commands::Checkout(_)
        | Commands::CheckoutIndex(_)
        | Commands::Switch(_)
        | Commands::Restore(_)
        | Commands::Rm(_)
        | Commands::Mv(_)
        | Commands::Merge(_)
        | Commands::Rebase(_)
        | Commands::Stash(_)
        | Commands::Clean(_)
        | Commands::CherryPick(_)
        | Commands::Revert(_)
        | Commands::Am(_)
        | Commands::Bisect(_)
        | Commands::Submodule(_)
        | Commands::Pull(_)
        | Commands::DiffFiles(_)
        | Commands::Mergetool(_)
        | Commands::Rerere(_)
        | Commands::Hydrate(_)
        | Commands::Dirty(_)
        | Commands::Layer(_)
        | Commands::SparseCheckout(_) => true,

        Commands::Diff(diff_args) => !diff_bypasses_work_tree(diff_args, argv, root_cmd),
        Commands::Grep(grep_args) => !grep_bypasses_work_tree(grep_args, grep_resolution, argv),
        Commands::Reset(reset_args) => {
            !(reset_args.soft
                && reset_args.pathspecs.is_empty()
                && !reset_args.pathspec_separator
                && reset_args.pathspec_from_file.is_none()
                && !reset_args.patch)
        }
        Commands::Apply(apply_args) => {
            !(apply_args.cached || apply_args.stat || apply_args.numstat || apply_args.summary)
        }
        Commands::DiffIndex(diff_index_args) => !diff_index_args.cached,

        Commands::Init(_)
        | Commands::Clone(_)
        | Commands::Config(_)
        | Commands::Lfs(_)
        | Commands::LsFiles(_)
        | Commands::Worktree(_)
        | Commands::Log(_)
        | Commands::Logfile(_)
        | Commands::Upgrade(_)
        | Commands::Ui(_)
        | Commands::Cache(_)
        | Commands::File(_)
        | Commands::Alternates(_)
        | Commands::Deps(_)
        | Commands::SparseView(_)
        | Commands::Metadata(_)
        | Commands::Memory(_)
        | Commands::Auth(_)
        | Commands::Login(_)
        | Commands::Whoami(_)
        | Commands::Logout(_)
        | Commands::Revision(_)
        | Commands::Service(_)
        | Commands::Shortlog(_)
        | Commands::Show(_)
        | Commands::ShowRef(_)
        | Commands::ShowBranch(_)
        | Commands::RangeDiff(_)
        | Commands::NameRev(_)
        | Commands::FormatPatch(_)
        | Commands::Mailinfo(_)
        | Commands::ForEachRef(_)
        | Commands::LsRemote(_)
        | Commands::LsTree(_)
        | Commands::SymbolicRef(_)
        | Commands::Var(_)
        | Commands::RevParse(_)
        | Commands::RevList(_)
        | Commands::Blame(_)
        | Commands::Describe(_)
        | Commands::Notes(_)
        | Commands::CatFile(_)
        | Commands::CheckIgnore(_)
        | Commands::CheckAttr(_)
        | Commands::CheckMailmap(_)
        | Commands::FastExport(_)
        | Commands::Bundle(_)
        | Commands::FastImport(_)
        | Commands::Completions(_)
        | Commands::Version(_)
        | Commands::Archive(_)
        | Commands::HashObject(_)
        | Commands::WriteTree(_)
        | Commands::Mktree(_)
        | Commands::Mktag(_)
        | Commands::CommitTree(_)
        | Commands::ReadTree(_)
        | Commands::UpdateIndex(_)
        | Commands::UpdateRef(_)
        | Commands::VerifyCommit(_)
        | Commands::VerifyPack(_)
        | Commands::CountObjects(_)
        | Commands::Branch(_)
        | Commands::Tag(_)
        | Commands::MergeFile(_)
        | Commands::MergeTree(_)
        | Commands::MergeBase(_)
        | Commands::FmtMergeMsg(_)
        | Commands::DiffTree(_)
        | Commands::DiffPairs(_)
        | Commands::Credential(_)
        | Commands::Push(_)
        | Commands::Fetch(_)
        | Commands::Fsck(_)
        | Commands::Gc(_)
        | Commands::Prune(_)
        | Commands::Maintenance(_)
        | Commands::Repack(_)
        | Commands::PackRefs(_)
        | Commands::CommitGraph(_)
        | Commands::Replace(_)
        | Commands::Reflog(_)
        | Commands::Op(_)
        | Commands::Remote(_)
        | Commands::Open(_)
        | Commands::Cloud(_)
        | Commands::Mega2(_)
        | Commands::Automation(_)
        | Commands::Sandbox(_)
        | Commands::Agent(_)
        | Commands::Review(_)
        | Commands::Investigate(_)
        | Commands::IndexPack(_)
        | Commands::PackObjects(_)
        | Commands::MultiPackIndex(_)
        | Commands::ReceivePack(_)
        | Commands::UploadPack(_)
        | Commands::Hooks(_) => false,
        #[cfg(feature = "fastcdc")]
        Commands::Media(_) => false,
    }
}

fn diff_bypasses_work_tree(
    diff_args: &command::diff::DiffArgs,
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> bool {
    if diff_args.no_index
        || diff_args.staged
        || (diff_args.old.is_some() && diff_args.new.is_some())
    {
        return true;
    }
    let Some((sub_idx, _)) = find_subcommand_index(argv) else {
        return false;
    };
    let mut built = root_cmd.clone();
    built.build();
    let Some(diff_cmd) = built.find_subcommand("diff") else {
        return false;
    };
    let mut positionals_before_dashdash = 0usize;
    let mut has_dotdot_range = false;
    let mut i = sub_idx + 1;
    while i < argv.len() {
        let Some(tok) = argv[i].to_str() else {
            positionals_before_dashdash += 1;
            i += 1;
            continue;
        };
        if tok == "--" {
            break;
        }
        if let Some(long_name) = tok.strip_prefix("--") {
            if !long_name.contains('=') {
                let takes_val = diff_cmd.get_arguments().any(|arg| {
                    (arg.get_long() == Some(long_name)
                        || arg
                            .get_all_aliases()
                            .is_some_and(|aliases| aliases.into_iter().any(|a| a == long_name)))
                        && arg.get_num_args().is_some_and(|r| r.min_values() >= 1)
                        && !arg.is_require_equals_set()
                });
                if takes_val {
                    i = (i + 2).min(argv.len());
                    continue;
                }
            }
            i += 1;
            continue;
        }
        if tok.starts_with('-') && tok.len() > 1 {
            if tok.len() == 2 {
                let short_ch = tok.chars().nth(1);
                let takes_val = short_ch.is_some_and(|ch| {
                    diff_cmd.get_arguments().any(|arg| {
                        (arg.get_short() == Some(ch)
                            || arg
                                .get_all_short_aliases()
                                .is_some_and(|aliases| aliases.into_iter().any(|a| a == ch)))
                            && arg.get_num_args().is_some_and(|r| r.min_values() >= 1)
                            && !arg.is_require_equals_set()
                    })
                });
                if takes_val {
                    i = (i + 2).min(argv.len());
                    continue;
                }
            }
            i += 1;
            continue;
        }
        positionals_before_dashdash += 1;
        if tok.contains("..") {
            has_dotdot_range = true;
        }
        i += 1;
    }
    has_dotdot_range || positionals_before_dashdash >= 2
}

fn grep_bypasses_work_tree(
    grep_args: &command::grep::GrepArgs,
    grep_resolution: &command::grep::argv::GrepArgvResolution,
    argv: &[std::ffi::OsString],
) -> bool {
    if grep_args.no_index {
        return true;
    }
    if let Some((sub_idx, _)) = find_subcommand_index(argv) {
        for tok in &argv[sub_idx + 1..] {
            let Some(s) = tok.to_str() else {
                continue;
            };
            if s == "--" {
                break;
            }
            if s == "--cached" || s == "--tree" || s.starts_with("--tree=") {
                return true;
            }
        }
    }
    let has_explicit_pattern = grep_resolution.expr_tokens.iter().any(|tok| {
        matches!(
            tok.kind,
            command::grep::argv::GrepExprTokenKind::Regexp(_)
                | command::grep::argv::GrepExprTokenKind::PatternFile(_)
        )
    });
    let before_dashdash = grep_resolution
        .raw_positionals
        .iter()
        .take_while(|p| !matches!(p, command::grep::argv::GrepRawPositional::DashDash))
        .count();
    if has_explicit_pattern {
        before_dashdash >= 1
    } else {
        before_dashdash >= 2
    }
}

fn lookup_declined_top_level_command(name: &str) -> Option<&'static DeclinedTopLevelCommand> {
    DECLINED_TOP_LEVEL_COMMANDS
        .iter()
        .find(|entry| entry.command == name)
}

/// A declined interactive flag (HF-14 / ADR-HF-14). Unknown clap arguments in
/// this table become `LBR-UNSUPPORTED-001` instead of a misleading usage error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeclinedInteractiveFlag {
    pub command: &'static str,
    pub nested: Option<&'static str>,
    pub flags: &'static [&'static str],
    pub message: &'static str,
    pub hints: &'static [&'static str],
    pub docs_anchor: &'static str,
}

/// Single source of truth for remaining D15/D16 interactive refusals.
pub const DECLINED_INTERACTIVE_FLAGS: &[DeclinedInteractiveFlag] = &[
    DeclinedInteractiveFlag {
        command: "add",
        nested: None,
        flags: &["-i", "--interactive"],
        message: "interactive add is not supported",
        hints: &[
            "see D15 in docs/development/commands/_compatibility.md",
            "use 'libra add -p' or 'libra add <pathspec>'",
        ],
        docs_anchor: "D15",
    },
    DeclinedInteractiveFlag {
        command: "stash",
        nested: None,
        flags: &["-p", "--patch"],
        message: "patch mode is not supported for stash",
        hints: &[
            "see D15 in docs/development/commands/_compatibility.md",
            "use 'libra stash push -m <message>' or 'libra stash push -- <pathspec>'",
        ],
        docs_anchor: "D15",
    },
    DeclinedInteractiveFlag {
        command: "stash",
        nested: Some("push"),
        flags: &["-p", "--patch"],
        message: "patch mode is not supported for stash push",
        hints: &[
            "see D15 in docs/development/commands/_compatibility.md",
            "use 'libra stash push -m <message>' or 'libra stash push -- <pathspec>'",
        ],
        docs_anchor: "D15",
    },
    DeclinedInteractiveFlag {
        command: "stash",
        nested: Some("push"),
        flags: &["--no-auto-advance"],
        message: "the option '--no-auto-advance' requires '--patch'",
        hints: &[
            "patch mode is not supported for stash push (D15)",
            "use 'libra stash push -m <message>' or 'libra stash push -- <pathspec>'",
        ],
        docs_anchor: "D15",
    },
    DeclinedInteractiveFlag {
        command: "stash",
        nested: Some("push"),
        flags: &["--auto-advance"],
        message: "the option '--auto-advance' requires '--patch'",
        hints: &[
            "patch mode is not supported for stash push (D15)",
            "use 'libra stash push -m <message>' or 'libra stash push -- <pathspec>'",
        ],
        docs_anchor: "D15",
    },
];

fn clap_invalid_arg(err: &clap::Error) -> Option<String> {
    match err.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(value)) => Some(value.clone()),
        _ => None,
    }
}

fn known_nested_subcommand(command: &str, token: &str) -> bool {
    matches!(
        (command, token),
        (
            "stash",
            "push" | "pop" | "list" | "apply" | "drop" | "show" | "branch" | "clear" | "save"
        )
    )
}

fn invocation_command_chain(argv: &[std::ffi::OsString]) -> Option<(&str, Option<&str>)> {
    let (index, _) = find_subcommand_index(argv)?;
    let command = argv.get(index)?.to_str()?;
    let nested = argv[index + 1..]
        .iter()
        .filter_map(|arg| arg.to_str())
        .find(|token| *token != "--" && !token.starts_with('-'))
        .filter(|token| known_nested_subcommand(command, token));
    Some((command, nested))
}

pub fn lookup_add_pathspec_from_file_conflict(argv: &[std::ffi::OsString]) -> Option<&'static str> {
    let (index, _) = find_subcommand_index(argv)?;
    if argv.get(index)?.to_str()? != "add" {
        return None;
    }
    let rest = &argv[index + 1..];
    let mut has_pathspec_from_file = false;
    let mut has_interactive = false;
    let mut has_edit = false;
    let mut i = 0;
    while i < rest.len() {
        let Some(token) = rest[i].to_str() else {
            i += 1;
            continue;
        };
        if token == "--" {
            break;
        }
        if token == "--pathspec-from-file" {
            has_pathspec_from_file = true;
            i += 2;
            continue;
        }
        if token.starts_with("--pathspec-from-file=") {
            has_pathspec_from_file = true;
            i += 1;
            continue;
        }
        if matches!(
            token,
            "--chmod" | "--color" | "--progress" | "--max-connections"
        ) {
            i += 2;
            continue;
        }
        if token == "--interactive" || token == "-i" {
            has_interactive = true;
        } else if token == "--edit" || token == "-e" {
            has_edit = true;
        } else if token.starts_with('-') && !token.starts_with("--") && token.len() > 2 {
            let short_cluster = &token[1..];
            if short_cluster.contains('i') {
                has_interactive = true;
            }
            if short_cluster.contains('e') {
                has_edit = true;
            }
        }
        i += 1;
    }
    if has_pathspec_from_file && has_interactive {
        Some("options '--pathspec-from-file' and '--interactive/--patch' cannot be used together")
    } else if has_pathspec_from_file && has_edit {
        Some("options '--pathspec-from-file' and '--edit' cannot be used together")
    } else {
        None
    }
}

pub fn lookup_declined_interactive(
    argv: &[std::ffi::OsString],
    err: &clap::Error,
) -> Option<&'static DeclinedInteractiveFlag> {
    let (command, nested) = invocation_command_chain(argv)?;
    let invalid = clap_invalid_arg(err);
    DECLINED_INTERACTIVE_FLAGS.iter().find(|entry| {
        if entry.command != command || entry.nested != nested {
            return false;
        }
        if let Some(flag) = invalid.as_deref() {
            return entry.flags.contains(&flag);
        }
        argv.iter()
            .filter_map(|arg| arg.to_str())
            .any(|token| entry.flags.contains(&token))
    })
}

fn classify_parse_error(argv: &[std::ffi::OsString], err: &clap::Error) -> CliError {
    let rendered = err.to_string();
    if let Some(index) = rendered.find("Could not find merge strategy '") {
        let tail = &rendered[index..];
        let message = tail
            .split_once('\'')
            .and_then(|(_, rest)| rest.split_once('\''))
            .map(|(name, _)| format!("Could not find merge strategy '{name}'."))
            .unwrap_or_else(|| "Could not find merge strategy.".to_string());
        return CliError::command_usage(message)
            .with_stable_code(utils::error::StableErrorCode::CliInvalidArguments)
            .with_exit_code(1);
    }
    if let Some(message) = lookup_add_pathspec_from_file_conflict(argv) {
        return CliError::command_usage(message);
    }
    if let Some(entry) = lookup_declined_interactive(argv, err) {
        let mut cli_error = CliError::failure(entry.message)
            .with_stable_code(utils::error::StableErrorCode::Unsupported);
        for hint in entry.hints {
            cli_error = cli_error.with_hint(*hint);
        }
        return cli_error;
    }
    if let Some(cmd) = is_top_level_unknown_command(argv, err) {
        if let Some(entry) = lookup_declined_top_level_command(&cmd) {
            let mut cli_error = CliError::failure(entry.message)
                .with_stable_code(utils::error::StableErrorCode::Unsupported);
            for hint in entry.hints {
                cli_error = cli_error.with_hint(*hint);
            }
            return cli_error;
        }
        let mut hints = top_level_unknown_command_hints(err);
        if cmd == "code" {
            hints.push(
                "`libra code` was removed; capture external agents with `libra agent`.".to_string(),
            );
        }
        if cmd == "usage" {
            hints.push(
                "`libra usage` was removed; provider usage stats only served the deleted developer agent and `agent_usage_stats` is frozen."
                    .to_string(),
            );
        }
        if cmd == "publish" {
            hints.push(
                "`libra publish` was removed; the read-only Cloudflare site host went with Code. Use `libra cloud` for repository backup."
                    .to_string(),
            );
        }
        let mut cli_error = CliError::unknown_command(format!(
            "libra: '{cmd}' is not a libra command. See 'libra --help'."
        ));
        for hint in hints {
            cli_error = cli_error.with_hint(hint);
        }
        return cli_error;
    }

    let protected_values = collect_protected_override_values(argv);
    let (message, usage, mut hints) = parse_error_components(err);
    let message = redact_protected_values(message, &protected_values);
    let usage = usage.map(|u| redact_protected_values(u, &protected_values));
    hints.extend(crate::utils::error::removed_code_web_alias_hints(argv));
    let mut cli_error = if find_subcommand_index(argv).is_some() {
        match err.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => CliError::parse_usage(message),
            _ => CliError::command_usage(message),
        }
    } else {
        CliError::parse_usage(message)
    };

    if let Some(usage) = usage {
        cli_error = cli_error.with_usage(usage);
    }
    for hint in hints {
        cli_error = cli_error.with_hint(redact_protected_values(hint, &protected_values));
    }

    cli_error
}

/// `libra hooks <provider> <event>` entry points (and the legacy hidden
/// alias `libra agent hooks <agent> <verb>` that pre-rename hook configs
/// still invoke) are called by external agent hosts (Claude Code, Codex) on
/// every lifecycle event — often under a host-side timeout and sometimes
/// with the Libra installation on a read-only filesystem (immutable
/// container, CI sandbox, read-only mount). A hook callback must stay
/// bounded and must not depend on the install directory being writable, so
/// [`parse_async`] dispatches hook entries immediately after argv parsing.
/// They therefore skip the auto-upgrade startup recovery gate and the
/// `upgrade.mode=auto` check (issue #502), the global configuration schema
/// policy, the worktree-scope pin and the central operation boundary (a
/// callback records no `libra op log` entry; capture state lives in the
/// capture catalog and `refs/libra/traces`). The next normal command still
/// runs every one of those steps.
fn command_is_agent_hook_entry(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Hooks(_)
            | Commands::Agent(command::agent::AgentArgs {
                command: command::agent::AgentSubcommand::Hooks(_),
                ..
            })
    )
}

/// Extract the installer-owned hook budget from one already-parsed hook
/// command and establish its deadline before normal CLI preflight begins.
/// The match is intentionally coupled to [`command_is_agent_hook_entry`], so
/// a new hook spelling cannot accidentally take the slow general dispatcher.
fn hook_capture_deadline_for_command(
    command: &Commands,
) -> CliResult<Option<crate::internal::ai::capture::ingress::CaptureDeadline>> {
    match command {
        Commands::Hooks(args) => {
            command::hooks::capture_deadline_from_budget_ms(args.capture_budget_ms)
        }
        Commands::Agent(command::agent::AgentArgs {
            command: command::agent::AgentSubcommand::Hooks(args),
            ..
        }) => command::hooks::capture_deadline_from_budget_ms(args.capture_budget_ms),
        _ => Ok(None),
    }
}

/// Kick off the `upgrade.mode=auto` check (§A.8) without ever blocking the
/// command. A network-free preflight decides whether a check is even due
/// (trust table, mode, official install, platform, cooldown/backoff); if so, a
/// detached `libra __upgrade-background` child runs the full verified check
/// and install off the critical path. The child has null stdio and is silent
/// on every failure (offline, unreachable, or slow access beyond its budget is
/// simply skipped), so the user's command is neither delayed nor notified and
/// `--json`/`--quiet` output is never interleaved or corrupted.
fn run_auto_upgrade_check_hook() {
    use crate::internal::upgrade::orchestrator;
    if orchestrator::auto_upgrade_check_due() {
        orchestrator::spawn_background_upgrade();
    }
}

/// Async CLI dispatcher — the actual orchestrator behind every Libra invocation.
///
/// Functional scope:
/// 1. Normalises argv (rewrites `log -<n>` shortcuts, strips a leading `--`).
/// 2. Resets the per-process warning tracker so `--exit-code-on-warning` cannot be
///    polluted by a previous invocation in long-lived processes (UI adapters, tests).
/// 3. Short-circuits the `help error-codes` topic before clap parsing because it
///    would otherwise be treated as an unknown subcommand.
/// 4. Parses with clap and translates every parse failure into a structured
///    [`CliError`] (see `classify_parse_error`).
/// 5. Validates command-specific arg constraints that clap cannot express (e.g.
///    `command::tag::validate_cli_args`).
/// 6. For commands that operate on a repository, runs repository preflight,
///    primes the global hash kind via `set_local_hash_kind_for_storage`, and
///    replays durable object-index repair markers.
/// 7. Resolves the global output flags into a single [`OutputConfig`] and dispatches
///    to the matching `command::*::execute_safe` handler.
/// 8. After success or failure, asynchronously waits up to 60 seconds for background
///    object indexing; durable markers preserve any work that exceeds the budget.
///
/// Boundary conditions:
/// - Concurrent in-process invocations are serialized because dispatch mutates
///   process-global state and drains one shared object-index queue.
/// - `--help` / `--version` are still rendered through clap so output matches user
///   expectations exactly; the function then returns `Ok(())` without dispatching.
/// - The `Init` arm explicitly restores the original CWD afterwards because the
///   handler may `cd` into a freshly-created repo and downstream callers (notably
///   the integration test suite and `--from-git-repository`) rely on the CWD being
///   stable across invocations.
/// - When `--exit-code-on-warning` is set and at least one warning was recorded, the
///   function returns a `CliError::failure` with stable code `WarningEmitted` even
///   though the underlying command succeeded.
pub async fn parse_async(args: Option<&[&str]>) -> CliResult<()> {
    command::ensure_lazy_fetch_port_registered();
    // `args_os`, not `args`: `env::args()` PANICS on an argument that is not
    // valid UTF-8, and a pathspec naming a file whose name is not UTF-8 is an
    // ordinary thing to type on Unix. The argv pipeline therefore carries
    // `OsString` all the way to clap (§B.4.3), and only the places that must
    // interpret a value as text ask for UTF-8 — failing with a usage error
    // there, on that one argument, instead of aborting the process.
    let argv: Vec<std::ffi::OsString> = match args {
        Some(args) => args.iter().map(std::ffi::OsString::from).collect(),
        None => env::args_os().collect(),
    };
    // Auto-upgrade candidate self-check (§A.7): recognized at the very front,
    // before any argv rewrite, warning-tracker/env side effect, clap parse,
    // repo preflight, schema migration or background task. It runs ONLY a
    // side-effect-free identity self-check and exits; it never forwards to a
    // real user command.
    // The RAW argv, not a filtered view: the probe is recognised by POSITION
    // (argv[1]), and dropping a token before it would shift that position.
    if let Some(probe) = command::upgrade::parse_probe_argv(&argv) {
        return crate::internal::config::with_cli_config_override_lease_sync(None, || {
            command::upgrade::run_probe(probe)
        });
    }
    // Detached auto-upgrade worker (§A.8): recognized at the very front too,
    // before clap, repo preflight, schema migration, or any background task.
    // It runs ONLY the verified auto-upgrade check + install and exits; it
    // never forwards to a user command and never touches repository state.
    if argv.get(1).and_then(|arg| arg.to_str())
        == Some(crate::internal::upgrade::orchestrator::BACKGROUND_UPGRADE_TOKEN)
    {
        return crate::internal::config::with_cli_config_override_lease(
            None,
            crate::internal::upgrade::orchestrator::run_background_upgrade_worker(),
        )
        .await;
    }
    if argv.get(1).and_then(|arg| arg.to_str())
        == Some(crate::internal::ai::capture::worker::WORKER_ARG)
    {
        if argv.len() != 2 {
            return Err(CliError::fatal(
                "capture recovery worker does not accept arguments".to_string(),
            ));
        }
        return crate::internal::config::with_cli_config_override_lease(
            None,
            command::agent::run_capture_recovery_worker(),
        )
        .await;
    }
    if argv.get(1).and_then(|arg| arg.to_str())
        == Some(crate::internal::ai::capture::spool::DRAIN_ARG)
    {
        if argv.len() != 2 {
            return Err(CliError::fatal(
                "capture spool drain does not accept arguments".to_string(),
            ));
        }
        return crate::internal::config::with_cli_config_override_lease(
            None,
            crate::internal::ai::capture::drain::run_from_repository(
                crate::command::hooks::spool_replay_provider,
            ),
        )
        .await
        .map_err(|error| {
            if error
                .chain()
                .any(|cause| cause.is::<crate::internal::ai::capture::drain::CaptureDatabaseBusy>())
            {
                CliError::fatal(
                    crate::internal::ai::capture::drain::CaptureDatabaseBusy.to_string(),
                )
                .with_stable_code(crate::utils::error::StableErrorCode::CaptureDatabaseBusy)
            } else if error.chain().any(|cause| {
                cause.is::<crate::internal::ai::capture::drain::CaptureSchemaTooNew>()
            }) {
                CliError::fatal(
                    crate::internal::ai::capture::drain::CaptureSchemaTooNew.to_string(),
                )
                .with_stable_code(crate::utils::error::StableErrorCode::CaptureSchemaTooNew)
            } else if let Some(class) =
                crate::internal::ai::capture::scope_binding::active_repository_failure_class(
                    &error,
                )
            {
                // The repository database is refused exactly as the hooks
                // refused it before they queued: path-free, stable code.
                crate::command::hooks::active_repository_failure_error(
                    class,
                    "capture spool drain failed",
                )
            } else if let Some(quarantined) = error
                .downcast_ref::<crate::internal::ai::capture::drain::CaptureEventsQuarantined>()
            {
                CliError::fatal(format!("capture spool drain: {quarantined}"))
            } else {
                CliError::fatal(
                    "capture spool drain could not store queued events; queued events stay in place, run `libra agent doctor`".to_string(),
                )
            }
        });
    }
    if argv.get(1).and_then(|arg| arg.to_str())
        == Some(crate::internal::ai::capture::spool::QUEUE_DRAIN_ARG)
    {
        if argv.len() != 2 {
            return Err(CliError::fatal(
                "capture queue drain does not accept arguments".to_string(),
            ));
        }
        #[cfg(feature = "storage-redb")]
        {
            return crate::internal::config::with_cli_config_override_lease(
                None,
                crate::internal::ai::capture::drain::run_queue_from_repository(),
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                if error.chain().any(|cause| {
                    cause.is::<crate::internal::ai::capture::drain::CaptureDatabaseBusy>()
                }) {
                    CliError::fatal(
                        crate::internal::ai::capture::drain::CaptureDatabaseBusy.to_string(),
                    )
                    .with_stable_code(crate::utils::error::StableErrorCode::CaptureDatabaseBusy)
                } else if error.chain().any(|cause| {
                    cause.is::<crate::internal::ai::capture::drain::CaptureSchemaTooNew>()
                }) {
                    CliError::fatal(
                        crate::internal::ai::capture::drain::CaptureSchemaTooNew.to_string(),
                    )
                    .with_stable_code(crate::utils::error::StableErrorCode::CaptureSchemaTooNew)
                } else if let Some(storage_err) =
                    error.downcast_ref::<crate::storage::StorageBackendError>()
                {
                    CliError::fatal(storage_err.to_string())
                        .with_stable_code(storage_err.stable_error_code())
                } else if let Some(class) =
                    crate::internal::ai::capture::scope_binding::active_repository_failure_class(
                        &error,
                    )
                {
                    crate::command::hooks::active_repository_failure_error(
                        class,
                        "capture queue drain failed",
                    )
                } else {
                    CliError::fatal(
                        "capture queue drain could not store queued events; queued events stay in place, run `libra agent doctor`".to_string(),
                    )
                }
            });
        }
        #[cfg(not(feature = "storage-redb"))]
        {
            return Err(crate::storage::StorageBackendError::UnsupportedBackend {
                requested: "redb".to_string(),
                detail: "this Libra binary was compiled without `storage-redb`".to_string(),
            }
            .into_cli_error());
        }
    }
    // MCP read worker (MC-29): before clap, schema migration, object-index
    // repair, and the auto-upgrade check. It only reads one server-built
    // request and writes one result.
    if crate::internal::ai::mcp_server::exec::is_read_worker_argv(&argv) {
        command::agent::bridge_adapter::ensure_bridge_vcs_port_registered();
        return crate::internal::config::with_cli_config_override_lease(
            None,
            crate::internal::ai::mcp_server::exec::run_read_worker(),
        )
        .await;
    }
    let _invocation_guard = CLI_INVOCATION_LOCK.lock().await;
    // Keep the large dispatcher out of the generic task-local wrapper's state
    // and poll-frame temporaries, including when called through exec_async.
    utils::client_storage::ClientStorage::with_background_index_failure_scope(Box::pin(
        parse_async_scoped(argv),
    ))
    .await
}

/// A UTF-8 view of argv for consumers that only match ASCII flags.
///
/// Tokens that are not valid UTF-8 are dropped rather than transcoded: they
/// are pathspecs as far as these consumers are concerned, and a lossy `?`
/// substitution would make one look like a different path.
fn utf8_argv_view(argv: &[std::ffi::OsString]) -> Vec<String> {
    argv.iter()
        .filter_map(|arg| arg.to_str().map(str::to_string))
        .collect()
}

/// W4-02 product decision: do not implement single-dash `-control`.
///
/// Clap would otherwise treat `-control` as a short-flag cluster and emit a
/// generic unknown-argument error. Fail closed with an actionable pointer to
/// the canonical `--control stdio` (or observe/write) forms.
///
/// Only the selected `code` subcommand is scanned, and tokens after `--` are
/// ignored so pathspecs like `libra add code -- -control` stay valid.
fn reject_unsupported_single_dash_control(
    argv: &[std::ffi::OsString],
    cli: &clap::Command,
) -> CliResult<()> {
    let Some((index, after_separator)) = find_subcommand_with_root(argv, cli) else {
        return Ok(());
    };
    // Tokens after a top-level `--` are pathspecs, not the `code` subcommand.
    if after_separator {
        return Ok(());
    }
    let Some(token) = argv.get(index).and_then(|arg| arg.to_str()) else {
        return Ok(());
    };
    let Some(code_cmd) = cli
        .get_subcommands()
        .find(|candidate| candidate.get_name() == "code")
    else {
        return Ok(());
    };
    let is_code =
        code_cmd.get_name() == token || code_cmd.get_all_aliases().any(|alias| alias == token);
    if !is_code {
        return Ok(());
    }
    let after_code = &argv[index + 1..];
    let end = after_code
        .iter()
        .position(|arg| arg.to_str() == Some("--"))
        .unwrap_or(after_code.len());
    if after_code[..end]
        .iter()
        .any(|arg| arg.to_str() == Some("-control"))
    {
        return Err(CliError::command_usage(
            "single-dash `-control` is unsupported; use `libra code --control stdio` for the JSON-RPC automation client (or `--control observe|write` for launch modes)",
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LegacyConfigOptionArity {
    Zero,
    One,
}

/// Summary of a raw (pre-normalization) legacy `config`/`cfg` invocation for
/// `command::config::check_upgrade_raw_argv` (ADR-CG-01).
#[derive(Debug, Default)]
pub(crate) struct LegacyConfigRawInspection {
    pub(crate) first_positional: Option<String>,
    pub(crate) has_second_positional: bool,
    pub(crate) has_file_or_blob: bool,
    pub(crate) has_default: bool,
    pub(crate) has_replace_all: bool,
    pub(crate) has_list_or_import: bool,
    pub(crate) has_get_or_unset_before_key: bool,
    pub(crate) has_post_key_action_flag: bool,
    pub(crate) action_flag_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct LegacyConfigScanState {
    key_idx: usize,
    has_explicit_read: bool,
    has_unset: bool,
    has_other_action: bool,
    has_default_before: bool,
}

fn legacy_clap_option_arity(
    cmd: &clap::Command,
    root_cmd: &clap::Command,
    token: &str,
) -> Option<LegacyConfigOptionArity> {
    if !token.starts_with('-') || token == "-" || token == "--" {
        return None;
    }
    let find_long = |name: &str| {
        cmd.get_arguments()
            .chain(root_cmd.get_arguments().filter(|arg| arg.is_global_set()))
            .find(|arg| {
                arg.get_long() == Some(name)
                    || arg
                        .get_all_aliases()
                        .is_some_and(|aliases| aliases.contains(&name))
            })
    };
    let find_short = |ch: char| {
        cmd.get_arguments()
            .chain(root_cmd.get_arguments().filter(|arg| arg.is_global_set()))
            .find(|arg| {
                arg.get_short() == Some(ch)
                    || arg
                        .get_all_short_aliases()
                        .is_some_and(|aliases| aliases.contains(&ch))
            })
    };

    if let Some(long_body) = token.strip_prefix("--") {
        let (name, has_eq) = match long_body.split_once('=') {
            Some((n, _)) => (n, true),
            None => (long_body, false),
        };
        if matches!(name, "help" | "version") {
            return Some(LegacyConfigOptionArity::Zero);
        }
        let arg = find_long(name)?;
        if !arg.get_action().takes_values() || has_eq || arg.is_require_equals_set() {
            return Some(LegacyConfigOptionArity::Zero);
        }
        return Some(LegacyConfigOptionArity::One);
    }

    let short_body = &token[1..];
    let mut chars = short_body.chars();
    let first = chars.next()?;
    if matches!(first, 'h' | 'V') && short_body.len() == first.len_utf8() {
        return Some(LegacyConfigOptionArity::Zero);
    }
    let arg = find_short(first)?;
    if arg.get_action().takes_values() {
        if short_body.len() > first.len_utf8() || arg.is_require_equals_set() {
            return Some(LegacyConfigOptionArity::Zero);
        }
        return Some(LegacyConfigOptionArity::One);
    }
    // Validate any remaining chars in a clustered short flag (e.g. `-lz`).
    let mut remaining = &short_body[first.len_utf8()..];
    while let Some(ch) = remaining.chars().next() {
        let next_arg = find_short(ch)?;
        remaining = &remaining[ch.len_utf8()..];
        if next_arg.get_action().takes_values() {
            if !remaining.is_empty() || next_arg.is_require_equals_set() {
                return Some(LegacyConfigOptionArity::Zero);
            }
            return Some(LegacyConfigOptionArity::One);
        }
    }
    Some(LegacyConfigOptionArity::Zero)
}

fn is_legacy_config_explicit_subcommand(config_cmd: &clap::Command, token: &str) -> bool {
    if token == "help" {
        return true;
    }
    config_cmd
        .get_subcommands()
        .any(|sub| sub.get_name() == token || sub.get_all_aliases().any(|alias| alias == token))
}

fn legacy_default_option_arity(token: &str) -> Option<LegacyConfigOptionArity> {
    if token == "-d" || token == "--default" {
        Some(LegacyConfigOptionArity::One)
    } else if token.starts_with("--default=") || (token.starts_with("-d") && token.len() > 2) {
        Some(LegacyConfigOptionArity::Zero)
    } else {
        None
    }
}

fn legacy_config_action_kind(token: &str) -> Option<&'static str> {
    match token {
        "--get" => Some("get"),
        "--get-all" => Some("get-all"),
        "--get-regexp" => Some("get-regexp"),
        "--unset" => Some("unset"),
        "--unset-all" => Some("unset-all"),
        "--add" => Some("add"),
        "--replace-all" => Some("replace-all"),
        "--list" | "-l" => Some("list"),
        "--import" => Some("import"),
        "--edit" | "-e" => Some("edit"),
        "--remove-section" => Some("remove-section"),
        "--rename-section" => Some("rename-section"),
        _ => None,
    }
}

/// Allowed read formatting / type / scope / global output modifiers after
/// `<key> --default <val>` (ADR-CG-01). Action flags (`--get`, `--unset`, ...)
/// and non-read options (`--file`, `-f`, `--blob`, ...) are intentionally
/// excluded so they remain isolated behind `--`.
fn post_default_read_modifier_arity(token: &str) -> Option<LegacyConfigOptionArity> {
    match token {
        "--show-origin" | "--show-scope" | "-z" | "--null" | "--bool" | "--int" | "--path"
        | "--expiry-date" | "--bool-or-int" | "--bool-or-str" | "--local" | "--global"
        | "--system" | "--json" | "-J" | "--machine" | "--no-pager" => {
            Some(LegacyConfigOptionArity::Zero)
        }
        "--type" => Some(LegacyConfigOptionArity::One),
        _ if token.starts_with("--type=") || token.starts_with("--json=") => {
            Some(LegacyConfigOptionArity::Zero)
        }
        _ => None,
    }
}

/// Allowed trailing read modifiers after `<key>` when an explicit read action
/// (`--get`, `--get-all`, `--get-regexp`) appeared before `<key>`.
fn post_explicit_read_modifier_arity(token: &str) -> Option<LegacyConfigOptionArity> {
    if let Some(arity) = legacy_default_option_arity(token) {
        return Some(arity);
    }
    if let Some(arity) = post_default_read_modifier_arity(token) {
        return Some(arity);
    }
    match token {
        "--name-only" | "--fixed-value" | "--worktree" => Some(LegacyConfigOptionArity::Zero),
        _ => None,
    }
}

fn post_unset_modifier_arity(token: &str) -> Option<LegacyConfigOptionArity> {
    match token {
        "--fixed-value" | "--local" | "--global" | "--system" | "--worktree" | "--json" | "-J"
        | "--machine" | "--no-pager" => Some(LegacyConfigOptionArity::Zero),
        _ if token.starts_with("--json=") => Some(LegacyConfigOptionArity::Zero),
        _ => None,
    }
}

fn find_config_subcommand_start(
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> Option<usize> {
    let mut i = 1usize;
    while i < argv.len() {
        let Some(tok) = argv[i].to_str() else {
            if is_joined_non_utf8_root_option(root_cmd, &argv[i]) {
                i += 1;
                continue;
            }
            return None;
        };
        if tok == "--" {
            return None;
        }
        if tok.starts_with('-') && tok != "-" {
            match legacy_clap_option_arity(root_cmd, root_cmd, tok)? {
                LegacyConfigOptionArity::Zero => i += 1,
                LegacyConfigOptionArity::One => i += 2,
            }
            continue;
        }
        if tok == "config" || tok == "cfg" {
            return Some(i + 1);
        }
        return None;
    }
    None
}

fn scan_legacy_config_key(
    argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> Option<LegacyConfigScanState> {
    let start = find_config_subcommand_start(argv, root_cmd)?;
    let config_cmd = root_cmd.find_subcommand("config")?;

    let mut i = start;
    let mut has_explicit_read = false;
    let mut has_unset = false;
    let mut has_other_action = false;
    let mut has_default_before = false;

    while i < argv.len() {
        let Some(tok) = argv[i].to_str() else {
            return Some(LegacyConfigScanState {
                key_idx: i,
                has_explicit_read,
                has_unset,
                has_other_action,
                has_default_before,
            });
        };
        if tok == "--" {
            // Caller already provided an explicit `--` delimiter before `<key>`.
            return None;
        }
        if tok.starts_with('-') && tok != "-" {
            let arity = legacy_clap_option_arity(config_cmd, root_cmd, tok)?;
            if legacy_default_option_arity(tok).is_some() {
                has_default_before = true;
            }
            match legacy_config_action_kind(tok) {
                Some("get" | "get-all" | "get-regexp") => has_explicit_read = true,
                Some("unset" | "unset-all") => has_unset = true,
                Some(_) => has_other_action = true,
                None => {}
            }
            i += match arity {
                LegacyConfigOptionArity::Zero => 1,
                LegacyConfigOptionArity::One => 2,
            };
            continue;
        }
        if !has_explicit_read
            && !has_unset
            && !has_other_action
            && is_legacy_config_explicit_subcommand(config_cmd, tok)
        {
            return None;
        }
        return Some(LegacyConfigScanState {
            key_idx: i,
            has_explicit_read,
            has_unset,
            has_other_action,
            has_default_before,
        });
    }
    None
}

/// Inspect a raw pre-normalization argv slice for `command::config::check_upgrade_raw_argv`
/// using the compiled `Cli` / `ConfigArgs` clap metadata (ADR-CG-01).
pub(crate) fn inspect_legacy_config_raw_argv(
    raw_argv: &[std::ffi::OsString],
    root_cmd: &clap::Command,
) -> Option<LegacyConfigRawInspection> {
    let start = find_config_subcommand_start(raw_argv, root_cmd)?;
    let config_cmd = root_cmd.find_subcommand("config")?;

    let mut info = LegacyConfigRawInspection::default();
    let mut i = start;
    let mut seen_dashdash = false;
    let mut has_any_action_before = false;

    while i < raw_argv.len() {
        let tok_opt = raw_argv[i].to_str();
        if !seen_dashdash && tok_opt == Some("--") {
            seen_dashdash = true;
            i += 1;
            continue;
        }
        if !seen_dashdash
            && info.first_positional.is_none()
            && let Some(tok) = tok_opt
            && tok.starts_with('-')
            && tok != "-"
        {
            let arity = legacy_clap_option_arity(config_cmd, root_cmd, tok)?;
            if tok == "--file"
                || tok == "-f"
                || tok.starts_with("--file=")
                || (tok.starts_with("-f") && tok.len() > 2)
                || tok == "--blob"
                || tok.starts_with("--blob=")
            {
                info.has_file_or_blob = true;
            }
            if legacy_default_option_arity(tok).is_some() {
                info.has_default = true;
            }
            match legacy_config_action_kind(tok) {
                Some("get" | "get-all" | "unset" | "unset-all") => {
                    info.action_flag_count += 1;
                    info.has_get_or_unset_before_key = true;
                    has_any_action_before = true;
                }
                Some("replace-all") => {
                    info.has_replace_all = true;
                    has_any_action_before = true;
                }
                Some("list" | "import") => {
                    info.has_list_or_import = true;
                    info.action_flag_count += 1;
                    has_any_action_before = true;
                }
                Some(_) => {
                    info.action_flag_count += 1;
                    has_any_action_before = true;
                }
                None => {}
            }
            i += match arity {
                LegacyConfigOptionArity::Zero => 1,
                LegacyConfigOptionArity::One => 2,
            };
            continue;
        }

        if info.first_positional.is_none() {
            let tok = tok_opt?;
            if !seen_dashdash
                && !has_any_action_before
                && is_legacy_config_explicit_subcommand(config_cmd, tok)
            {
                return None;
            }
            info.first_positional = Some(tok.to_string());
            i += 1;
            continue;
        }

        // Tokens after the first positional operand (only relevant when first_positional
        // targets `upgrade.*`).
        if !seen_dashdash && let Some(tok) = tok_opt {
            if legacy_default_option_arity(tok).is_some() {
                info.has_default = true;
                i += match legacy_default_option_arity(tok) {
                    Some(LegacyConfigOptionArity::One) => 2,
                    _ => 1,
                };
                continue;
            }
            if legacy_config_action_kind(tok).is_some() {
                info.has_post_key_action_flag = true;
                i += 1;
                continue;
            }
            if tok == "--file"
                || tok == "-f"
                || tok.starts_with("--file=")
                || (tok.starts_with("-f") && tok.len() > 2)
                || tok == "--blob"
                || tok.starts_with("--blob=")
            {
                info.has_file_or_blob = true;
                i += match legacy_clap_option_arity(config_cmd, root_cmd, tok) {
                    Some(LegacyConfigOptionArity::One) => 2,
                    _ => 1,
                };
                continue;
            }
        }
        info.has_second_positional = true;
        i += 1;
    }

    Some(info)
}

/// Conservatively normalize legacy `config`/`cfg` argv before `Cli::try_parse_from`
/// (ADR-CG-01):
/// - Preserves `-d`/`--default`/`--default=<v>`/`-d<v>` immediately after `<key>`
///   (and allowed read modifiers thereafter) without inserting `--` before them.
/// - Isolates hyphen-prefixed values / flag-like values / negative value-patterns
///   after `<key>` behind `--` so clap treats them as positional operands.
/// - Leaves explicit subcommands, already-delimited argv, unknown pre-key flags,
///   and all other commands completely unchanged.
fn normalize_legacy_config_argv(
    argv: Vec<std::ffi::OsString>,
    root_cmd: &clap::Command,
) -> Vec<std::ffi::OsString> {
    let Some(state) = scan_legacy_config_key(&argv, root_cmd) else {
        return argv;
    };
    let after_key = state.key_idx + 1;
    if after_key >= argv.len() || argv[after_key] == "--" {
        return argv;
    }

    // Mode 1: Bare legacy (`config <key> ...` with no action flag before `<key>`).
    if !state.has_explicit_read && !state.has_unset && !state.has_other_action {
        if !state.has_default_before
            && let Some(first_after) = argv[after_key].to_str()
            && let Some(def_arity) = legacy_default_option_arity(first_after)
        {
            let mut out = Vec::with_capacity(argv.len() + 1);
            out.extend_from_slice(&argv[..=state.key_idx]);
            let mut j = after_key;
            match def_arity {
                LegacyConfigOptionArity::Zero => {
                    out.push(argv[j].clone());
                    j += 1;
                }
                LegacyConfigOptionArity::One => {
                    out.push(argv[j].clone());
                    j += 1;
                    if j < argv.len() {
                        out.push(argv[j].clone());
                        j += 1;
                    }
                }
            }
            while j < argv.len() {
                let Some(tok) = argv[j].to_str() else {
                    out.extend_from_slice(&argv[j..]);
                    return out;
                };
                if tok == "--" {
                    out.extend_from_slice(&argv[j..]);
                    return out;
                }
                if let Some(mod_arity) = post_default_read_modifier_arity(tok) {
                    out.push(argv[j].clone());
                    j += 1;
                    if mod_arity == LegacyConfigOptionArity::One && j < argv.len() {
                        out.push(argv[j].clone());
                        j += 1;
                    }
                    continue;
                }
                // Any non-allowed flag or extra operand after `<key> --default <val>`
                // is isolated behind `--` so action/file flags never execute as options.
                out.push(std::ffi::OsString::from("--"));
                out.extend_from_slice(&argv[j..]);
                return out;
            }
            return out;
        }

        // First token after `<key>` is NOT a default option: isolate hyphen-prefixed
        // values / flag-like values immediately after `<key>` behind `--`.
        let needs_delimiter = argv[after_key..].iter().any(|arg| {
            arg.to_str()
                .is_some_and(|tok| tok.starts_with('-') && tok != "-" && tok != "--")
        });
        if needs_delimiter {
            let mut out = Vec::with_capacity(argv.len() + 1);
            out.extend_from_slice(&argv[..=state.key_idx]);
            out.push(std::ffi::OsString::from("--"));
            out.extend_from_slice(&argv[after_key..]);
            return out;
        }
        return argv;
    }

    // Mode 2: Explicit read action (`--get`, `--get-all`, `--get-regexp`).
    if state.has_explicit_read {
        let mut out = Vec::with_capacity(argv.len() + 1);
        out.extend_from_slice(&argv[..=state.key_idx]);
        let mut j = after_key;
        while j < argv.len() {
            let Some(tok) = argv[j].to_str() else {
                out.push(argv[j].clone());
                j += 1;
                continue;
            };
            if tok == "--" {
                out.extend_from_slice(&argv[j..]);
                return out;
            }
            if let Some(arity) = post_explicit_read_modifier_arity(tok) {
                out.push(argv[j].clone());
                j += 1;
                if arity == LegacyConfigOptionArity::One && j < argv.len() {
                    out.push(argv[j].clone());
                    j += 1;
                }
                continue;
            }
            if tok.starts_with('-') && tok != "-" {
                out.push(std::ffi::OsString::from("--"));
                out.extend_from_slice(&argv[j..]);
                return out;
            }
            out.push(argv[j].clone());
            j += 1;
        }
        return out;
    }

    // Mode 3: Explicit unset (`--unset`, `--unset-all`).
    if state.has_unset {
        let mut out = Vec::with_capacity(argv.len() + 1);
        out.extend_from_slice(&argv[..=state.key_idx]);
        let mut j = after_key;
        while j < argv.len() {
            let Some(tok) = argv[j].to_str() else {
                out.push(argv[j].clone());
                j += 1;
                continue;
            };
            if tok == "--" {
                out.extend_from_slice(&argv[j..]);
                return out;
            }
            if post_unset_modifier_arity(tok).is_some() {
                out.push(argv[j].clone());
                j += 1;
                continue;
            }
            if tok.starts_with('-') && tok != "-" {
                out.push(std::ffi::OsString::from("--"));
                out.extend_from_slice(&argv[j..]);
                return out;
            }
            out.push(argv[j].clone());
            j += 1;
        }
        return out;
    }

    // Mode 4: Other explicit actions (`--add`, `--replace-all`, etc.).
    let needs_delimiter = argv[after_key..].iter().any(|arg| {
        arg.to_str()
            .is_some_and(|tok| tok.starts_with('-') && tok != "-" && tok != "--")
    });
    if needs_delimiter {
        let mut out = Vec::with_capacity(argv.len() + 1);
        out.extend_from_slice(&argv[..=state.key_idx]);
        out.push(std::ffi::OsString::from("--"));
        out.extend_from_slice(&argv[after_key..]);
        return out;
    }
    argv
}

/// Prepare an already-normalized legacy `config`/`cfg` argv for `Cli::try_parse_from`
/// (which uses `trailing_var_arg = true` on `ConfigArgs::operands`):
/// lifts un-delimited post-key options ahead of `<key>` and places `--` before
/// the positional operands so global flags like `--json=compact`/`--machine`/
/// `--global`/`-z` placed as literal values are never parsed as flags, while
/// un-delimited `-d`/`--default` and allowed read modifiers ARE parsed by clap.
fn prepare_config_argv_for_clap(
    argv: Vec<std::ffi::OsString>,
    root_cmd: &clap::Command,
) -> Vec<std::ffi::OsString> {
    let Some(state) = scan_legacy_config_key(&argv, root_cmd) else {
        return argv;
    };
    let after_key = state.key_idx + 1;
    if after_key >= argv.len() {
        return argv;
    }

    let mut lifted_options: Vec<std::ffi::OsString> = Vec::new();
    let mut positionals: Vec<std::ffi::OsString> = Vec::new();
    positionals.push(argv[state.key_idx].clone());

    let mut j = after_key;
    let mut after_dashdash = false;
    while j < argv.len() {
        if !after_dashdash && argv[j] == "--" {
            after_dashdash = true;
            j += 1;
            continue;
        }
        if !after_dashdash
            && let Some(tok) = argv[j].to_str()
            && tok.starts_with('-')
            && tok != "-"
        {
            let opt_arity = if state.has_explicit_read {
                post_explicit_read_modifier_arity(tok)
            } else if state.has_unset {
                post_unset_modifier_arity(tok)
            } else if !state.has_other_action {
                legacy_default_option_arity(tok).or_else(|| post_default_read_modifier_arity(tok))
            } else {
                None
            };
            if let Some(arity) = opt_arity {
                lifted_options.push(argv[j].clone());
                j += 1;
                if arity == LegacyConfigOptionArity::One && j < argv.len() {
                    lifted_options.push(argv[j].clone());
                    j += 1;
                }
                continue;
            }
        }
        positionals.push(argv[j].clone());
        j += 1;
    }

    if lifted_options.is_empty() && !after_dashdash {
        return argv;
    }

    let mut out = Vec::with_capacity(argv.len() + 1);
    out.extend_from_slice(&argv[..state.key_idx]);
    out.extend(lifted_options);
    out.push(std::ffi::OsString::from("--"));
    out.extend(positionals);
    out
}

#[cfg(debug_assertions)]
async fn maybe_execute_in_scope_cli_override_hook() -> CliResult<bool> {
    let Some(hook) = active_cli_override_lifecycle_hook() else {
        return Ok(false);
    };
    match hook {
        CliOverrideLifecycleHook::PanicInScope => {
            if crate::internal::config::current_cli_config_overrides().is_none() {
                return Err(CliError::fatal(
                    "expected active cli config override scope before test panic",
                ));
            }
            panic!("CO-13 test panic inside cli config override scope");
        }
        CliOverrideLifecycleHook::CancelAndSubsequentRead => {
            let control = CLI_OVERRIDE_HOOK_CONTROL
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            let Some(control) = control else {
                return Ok(false);
            };
            let active = crate::internal::config::read_cascaded_config_value_strict(
                crate::internal::config::LocalIdentityTarget::CurrentRepo,
                "status.branch",
            )
            .await
            .map_err(|e| CliError::fatal(format!("failed reading active override: {e}")))?
            .unwrap_or_else(|| String::from("<none>"));
            if let Ok(mut tx_slot) = control.ready_tx.lock()
                && let Some(tx) = tx_slot.take()
            {
                let _ = tx.send(active);
            }
            std::future::pending::<()>().await;
            Ok(true)
        }
        CliOverrideLifecycleHook::DetachedRevoke
        | CliOverrideLifecycleHook::WorkerJoin
        | CliOverrideLifecycleHook::CopiedCancel
        | CliOverrideLifecycleHook::CopiedNoWriteNoOutput => {
            let control = CLI_OVERRIDE_HOOK_CONTROL
                .lock()
                .ok()
                .and_then(|slot| slot.clone());
            let Some(control) = control else {
                return Ok(false);
            };
            let probe_key: &'static str = match hook {
                CliOverrideLifecycleHook::DetachedRevoke => "custom.worker20",
                CliOverrideLifecycleHook::WorkerJoin => "custom.join20",
                CliOverrideLifecycleHook::CopiedCancel => "custom.copied34",
                CliOverrideLifecycleHook::CopiedNoWriteNoOutput => "custom.copied34out",
                CliOverrideLifecycleHook::PanicInScope
                | CliOverrideLifecycleHook::CancelAndSubsequentRead => return Ok(false),
            };
            let wait_for_cancel = matches!(
                hook,
                CliOverrideLifecycleHook::CopiedCancel
                    | CliOverrideLifecycleHook::CopiedNoWriteNoOutput
            );
            let sink_path =
                std::env::var_os("LIBRA_TEST_WORKER_SINK").map(std::path::PathBuf::from);
            let (worker_ready_tx, worker_ready_rx) = tokio::sync::oneshot::channel::<()>();
            let worker_handle =
                crate::internal::config::spawn_with_cli_config_override_lease(async move {
                    let lease = crate::internal::config::capture_cli_config_override_lease();
                    let copied: Option<String> =
                        crate::internal::config::current_cli_config_override_last(probe_key)
                            .map(|entry| entry.value);
                    let observed_before = copied
                        .as_deref()
                        .filter(|v| !v.is_empty())
                        .map(|_| String::from("materialized"));
                    let _ = worker_ready_tx.send(());
                    if let Some(ref active_lease) = lease {
                        active_lease.revoked().await;
                    }
                    let post_revoke_ran = lease
                        .as_ref()
                        .and_then(|active_lease| {
                            active_lease.run_if_active(|| {
                                if let Some(ref val) = copied {
                                    if let Some(ref path) = sink_path {
                                        let _ = std::fs::write(path, val);
                                    }
                                    println!("{val}");
                                }
                            })
                        })
                        .is_some();
                    drop(copied);
                    let observed_after =
                        crate::internal::config::current_cli_config_override_last(probe_key)
                            .map(|entry| entry.value);
                    HookWorkerOutcome {
                        observed_before,
                        observed_after,
                        post_revoke_ran,
                    }
                });
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), worker_ready_rx).await;
            if let Ok(mut tx_slot) = control.worker_tx.lock()
                && let Some(tx) = tx_slot.take()
            {
                let _ = tx.send(worker_handle);
            }
            if let Ok(mut tx_slot) = control.ready_tx.lock()
                && let Some(tx) = tx_slot.take()
            {
                let _ = tx.send(String::from("worker_ready"));
            }
            if wait_for_cancel {
                std::future::pending::<()>().await;
            }
            Ok(true)
        }
    }
}

async fn parse_async_scoped(argv: Vec<std::ffi::OsString>) -> CliResult<()> {
    let trace2_session = std::sync::Arc::new(utils::trace2::Trace2Session::from_env());
    trace2_session.emit_version();
    trace2_session.emit_start(&argv);
    let result = utils::trace2::with_session(
        trace2_session.clone(),
        Box::pin(parse_async_scoped_inner(argv, trace2_session.clone())),
    )
    .await;
    let exit_code = match &result {
        Ok(()) => 0,
        Err(err) => err.exit_code(),
    };
    trace2_session.emit_exit(exit_code);
    result
}

async fn parse_async_scoped_inner(
    argv: Vec<std::ffi::OsString>,
    trace2_session: std::sync::Arc<utils::trace2::Trace2Session>,
) -> CliResult<()> {
    // Reset per-invocation warnings before early rejection so stale warnings
    // from prior in-process calls can never surface on protected-key errors
    // (ADR-CFG-05, CO-15).
    utils::output::reset_warning_tracker();
    // Reject reserved/protected `-c <key>=<value>` overrides on the raw argv
    // BEFORE alias expansion, rewrites, clap parsing, or any persistent config/
    // repository file open (ADR-CFG-02, ADR-CFG-05, CO-14, CO-27, CO-28, CO-15).
    let mut root_cmd = invocation_command(&argv);
    reject_protected_root_config_overrides(&argv, &root_cmd)?;
    let argv_before_alias = argv.clone();
    let argv = match expand_git_aliases(argv, &root_cmd).await? {
        AliasExpansionOutcome::Argv(expanded) => expanded,
        AliasExpansionOutcome::Shell(inv) => return execute_shell_alias(inv),
    };
    if argv != argv_before_alias {
        utils::trace::emit_expanded_builtin_trace(&argv);
    } else {
        utils::trace::emit_builtin_trace_if_not_emitted(&argv);
    }
    remember_error_render_argv(&argv);
    let argv = extract_git_dir_and_work_tree_overrides(argv, &root_cmd)?;
    let argv = rewrite_short_number_args(argv, "log");
    let argv = rewrite_short_number_args(argv, "reflog");
    // `format-patch -<n>` is Git's "last n commits" shorthand (the same numeric
    // form `log -<n>` uses); it rewrites to the hidden `--last-n <n>`.
    let argv = rewrite_short_number_args_to(argv, "format-patch", "--last-n");
    // `shortlog -<n>` is Git's `--max-count=<n>` (the traversal limit).
    let argv = rewrite_short_number_args_to(argv, "shortlog", "--max-count");
    let argv = rewrite_format_patch_rename_args(argv);
    let argv = command::commit::rewrite_commit_gpg_sign_args(argv);
    let argv = command::tag::rewrite_tag_n_lines_args(argv);
    let argv = rewrite_index_pack_progress_args(argv);
    let argv = rewrite_boolean_progress_args(argv)?;
    let argv = rewrite_push_progress_args(argv);
    let argv = rewrite_clone_progress_args(argv);
    let argv = rewrite_pull_args(argv);
    let argv = rewrite_reset_pathspec_separator_args(argv);
    let argv = command::checkout::rewrite_checkout_pathspec_separator_args(argv);
    let argv = rewrite_show_pathspec_separator_args(argv);
    // §B.4.3 (R0-4): rewrite the status/st argument slice so Git's raw
    // `--find-renames` grammar survives clap and the three rename spellings
    // obey true last-one-wins via the occurrence list.
    let argv = rewrite_rev_list_count_args(argv, &root_cmd);
    let status_resolution = command::status::normalize_status_argv(argv.clone(), &root_cmd);
    let grep_resolution =
        command::grep::argv::normalize_grep_argv(status_resolution.argv.clone(), &root_cmd);
    let archive_subcommand = find_subcommand_with_root(&grep_resolution.argv, &root_cmd);
    let archive_projection = command::archive::argv::project_archive_argv(
        grep_resolution.argv.clone(),
        archive_subcommand,
    );
    let argv = rewrite_bare_stash_args(archive_projection.argv.clone())?;
    let (argv, log_identity_filters) = normalize_log_identity_patterns(argv);
    // Same reasoning as above, for the consumers below that inspect argv.
    let utf8_argv = utf8_argv_view(&argv);
    reject_unsupported_single_dash_control(&argv, &root_cmd)?;
    prepare_cli_invocation_state();
    if is_error_codes_help_topic(&argv) {
        return print_error_codes_help();
    }
    let argv = strip_empty_leading_dash_c(argv);
    let raw_before_normalize = argv.clone();
    command::config::check_upgrade_raw_argv(&raw_before_normalize, &root_cmd)?;
    let argv = normalize_legacy_config_argv(argv, &root_cmd);
    let argv = prepare_config_argv_for_clap(argv, &root_cmd);
    remember_error_render_argv(&argv);
    // Reuse the grammar for normalization, parsing and the bare worktree guard.
    let canonical = canonical_command_name_from_argv(&argv, &root_cmd);
    let parsed = root_cmd
        .try_get_matches_from_mut(argv.clone())
        .and_then(|mut matches| {
            <Cli as clap::FromArgMatches>::from_arg_matches_mut(&mut matches)
                .map_err(|error| error.format(&mut Cli::command()))
        });
    // Error text, help, and spelling suggestions must use the public grammar.
    let parsed = if parsed.is_err() && argv.get(1).is_some_and(|arg| arg == "hooks") {
        Cli::try_parse_from(argv.clone())
    } else {
        parsed
    };
    let mut args = match parsed {
        Ok(args) => args,
        Err(err) => match err.kind() {
            ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                err.print().map_err(|print_err| {
                    CliError::fatal(format!("failed to write clap output: {print_err}"))
                })?;
                return Ok(());
            }
            _ => return Err(classify_parse_error(&argv, &err)),
        },
    };
    if let Some(cmd_name) = canonical {
        trace2_session.emit_cmd_name(&cmd_name);
    }
    if matches!(args.command, Commands::Ui(_)) && !args.config_overrides.is_empty() {
        return Err(ui_config_override_error());
    }
    let cli_config_overrides = crate::internal::config::CliConfigOverrides::parse_all(
        &args.config_overrides,
    )
    .map_err(|err| {
        CliError::command_usage(err.to_string())
            .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments)
    })?;
    if !cli_config_overrides.is_empty()
        && let Commands::Config(ref cfg) = args.command
    {
        command::config::reject_unsupported_cli_config_overrides_preflight(cfg)?;
    }
    let dispatch_future = Box::pin(async move {
        #[cfg(debug_assertions)]
        if maybe_execute_in_scope_cli_override_hook().await? {
            return Ok(());
        }
        // RL-06 / ADR-RL-06: scan the post-`rev-list` argv tokens in order so
        // `--not`, `--all`, `--branches`, `--tags`, `--remotes`, `--glob`,
        // `--exclude`, and RL-05 implicit-path ordering preserve exact argv order.
        if let Commands::RevList(ref mut rev_list_args) = args.command {
            let mut built = Cli::command();
            built.build();
            if let Some((rev_list_idx, _)) = find_subcommand_index(&argv)
                && let Some(rev_list_cmd) = built.find_subcommand("rev-list")
            {
                rev_list_args.scanned_inputs = Some(command::rev_list_input::scan_rev_list_inputs(
                    &argv[rev_list_idx + 1..],
                    rev_list_cmd,
                ));
            }
        }
        crate::utils::util::set_global_bare_context(args.bare);
        if args.bare
            && let Commands::Init(init) = &mut args.command
        {
            init.bare = true;
        }
        if let Some(ref attr_source) = args.attr_source {
            crate::utils::attributes::set_cli_attr_source(Some(attr_source.clone()));
        }
        for directory in &args.current_dir {
            if directory.as_os_str().is_empty() {
                continue;
            }
            std::env::set_current_dir(directory).map_err(|error| {
                CliError::fatal(format!(
                    "cannot change to '{}': {error}",
                    directory.display()
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed)
            })?;
        }
        SKIP_REPOSITORY_FORMAT_VALIDATION.store(
            matches!(&args.command, Commands::Config(_)),
            std::sync::atomic::Ordering::Relaxed,
        );
        let log_diff_format_positions = if matches!(&args.command, Commands::Log(_)) {
            let parsed_matches = <Cli as clap::CommandFactory>::command()
                .try_get_matches_from(argv.clone())
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to recover log option order after successful CLI parsing: {error}"
                    ))
                    .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
                })?;
            let log_matches = parsed_matches.subcommand_matches("log").ok_or_else(|| {
                CliError::fatal("failed to recover parsed `log` command options")
                    .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
            })?;
            Some(command::log::diff_format_positions(log_matches))
        } else {
            None
        };
        let cloud_restore_explicit_host = if matches!(
            &args.command,
            Commands::Cloud(command::cloud::CloudArgs {
                command: command::cloud::CloudCommand::Restore(restore_args),
            }) if !restore_args.managed.managed
        ) {
            let parsed_matches = <Cli as clap::CommandFactory>::command()
                .try_get_matches_from(argv.clone())
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to inspect `cloud restore` CLI flags after parsing: {error}"
                    ))
                    .with_stable_code(crate::utils::error::StableErrorCode::InternalInvariant)
                })?;
            parsed_matches
                .subcommand_matches("cloud")
                .and_then(|cloud_matches| cloud_matches.subcommand_matches("restore"))
                .is_some_and(|restore_matches| {
                    restore_matches.value_source("host")
                        == Some(clap::parser::ValueSource::CommandLine)
                })
        } else {
            false
        };
        // Managed hook callbacks run beneath their provider's short timeout.
        // Establish the dual-clock deadline immediately after argv parsing, then
        // take the deliberately narrow dispatch below before global config,
        // operation-log, worktree-pin, or repository preflight work can consume
        // that host budget.
        let is_agent_hook_entry = command_is_agent_hook_entry(&args.command);
        let hook_deadline = if is_agent_hook_entry {
            hook_capture_deadline_for_command(&args.command)?
        } else {
            None
        };
        // Declare structured output as soon as clap has established the global
        // intent. `apply_global_runtime_flags` can emit validation warnings (for
        // example for a malformed environment value), and a JSON/machine caller
        // must never receive one of those diagnostics on stderr before the
        // command has a chance to render its structured envelope.
        utils::output::set_structured_output(args.json.is_some() || args.machine);
        // ADR-IG-03 item 2: a hard-killed `init --from-git-repository` leaves a
        // repository that cannot be opened by the operation boundary (no
        // `libra.repoid`). Resolve the retry here, before any of that machinery,
        // so a retry is possible at all.
        if let Commands::Init(init_args) = &args.command
            && let Some(aside) =
                command::init::preflight_conversion_retry(init_args).map_err(CliError::from)?
        {
            eprintln!(
                "warning: the interrupted Git conversion was moved aside to '{}'",
                aside.display()
            );
        }
        if is_agent_hook_entry {
            apply_global_runtime_flags(&args)?;
            let color_explicit = args.no_color || args.color.is_some();
            let color = if args.no_color {
                "never"
            } else {
                args.color.as_deref().unwrap_or("auto")
            };
            let output = OutputConfig::resolve(
                args.json.as_deref(),
                args.machine,
                args.no_pager,
                color,
                args.quiet,
                args.exit_code_on_warning,
                &args.progress,
            );
            output.apply_color_override();
            utils::output::set_explicit_color(color_explicit);
            utils::output::set_structured_output(output.is_json());
            return match args.command {
                Commands::Hooks(cmd_args) => {
                    command::hooks::execute_safe(cmd_args, &output, hook_deadline).await
                }
                Commands::Agent(cmd_args) => {
                    command::agent::execute_safe(cmd_args, &output, hook_deadline).await
                }
                _ => Err(CliError::fatal(
                    "internal error: hook dispatcher received a non-hook command",
                )),
            };
        }
        let _invocation_scope = if command_uses_ambient_repository(&args.command) {
            Some(pin_invocation_scope_for(utils::util::cur_dir())?)
        } else if let Commands::Init(init_args) = &args.command
            && let Some(reinit_target) = command::init::existing_reinit_target(init_args)
        {
            Some(pin_invocation_scope_for(reinit_target)?)
        } else {
            None
        };
        // OL-09 census seam: every concrete CLI command is classified before any
        // dispatch-specific mutation code runs. The actual operation transaction
        // is owned by the command/Agent boundary; keeping this call at the
        // central parse seam prevents a new surface from bypassing classification.
        let schema_doctor = matches!(&args.command, Commands::Config(cfg) if command::config::is_schema_doctor_request(cfg));
        let operation_class =
            operation_class_for_command(&args.command, args.quiet || args.machine).await;
        // Hook callbacks never reach this point: they were dispatched above,
        // before the central operation boundary could open the operation log.
        let use_central_operation_boundary =
            !command_has_existing_operation_boundary(&args.command);
        // Read-only commands must not charge their census diagnostic to the
        // active logfile; `logfile info` reports rolled-file sizes exactly.
        if !matches!(
            operation_class,
            crate::internal::operation::MutationClass::ReadOnly
        ) {
            tracing::debug!(
                ?operation_class,
                "classified CLI operation mutation surface"
            );
        }
        if let Commands::Diff(diff_args) = &mut args.command {
            command::diff::record_algorithm_selector_events(diff_args, &utf8_argv);
        }
        apply_global_runtime_flags(&args)?;
        // The output mode was declared immediately after parsing, before global
        // runtime validation. Keep it in place through preflight, whose warnings
        // must likewise stay inside the structured envelope.
        // Debug-only seam: the delivery matrix for PREFLIGHT warnings (raised
        // before any command runs) is otherwise only reachable by corrupting a
        // repository, so tests inject one here instead.
        #[cfg(debug_assertions)]
        if let Ok(message) = std::env::var("LIBRA_TEST_PREFLIGHT_WARNING")
            && !message.is_empty()
        {
            utils::error::emit_warning(message);
        }
        // Auto-upgrade transaction recovery gate (§A.7/§A.10): a crashed install
        // must be resolved before any repo preflight or user command runs. Inert
        // (no I/O) until release keys are provisioned; a fatal, unrecoverable
        // transaction exits here rather than running the user's command.
        // Diagnosis must not mutate the installation or inspect other DB scopes,
        // including when its own argument validation will reject the invocation.
        // Agent hook entries never reach the gate (issue #502): they were
        // dispatched above, because the recovery lock lives in the install
        // directory, which may be a read-only mount in hook host sandboxes, and a
        // callback must not pay for or warn about unrelated self-update work.
        if let Commands::Cloud(cloud_args) = &args.command {
            command::cloud::validate_cli_args_with_restore_host(
                cloud_args,
                cloud_restore_explicit_host,
            )?;
        }
        if !schema_doctor {
            crate::internal::upgrade::orchestrator::startup_recovery_gate().await?;
            enforce_global_config_schema_policy(&args.command).await?;
        }
        if let Commands::Tag(tag_args) = &args.command {
            command::tag::validate_cli_args(tag_args)?;
        }
        if let Commands::FormatPatch(format_patch_args) = &args.command {
            command::format_patch::validate_cli_args(format_patch_args)?;
        }
        let require_complete_object_index = command_requires_complete_object_index(&args.command);
        enforce_sparse_checkout_guard(&args.command).await?;
        let preflight = command_preflight(&args.command, args.json.is_some() || args.machine)?;
        // RB-16 AC5–AC6: route backend resolution, `finalized == false` check, and
        // pre-unlock `LBR-CLI-003` gate through `crate::storage::backend`.
        let _active_storage_backend = resolve_cli_storage_backend(preflight.storage.as_deref())?;
        // ADR-IG-04 (issue #487): an interrupted Git conversion leaves a
        // valid-looking but history-less repository. Refuse every command except
        // `init` (which owns the retry) instead of presenting it as empty.
        if let Some(storage) = preflight.storage.as_deref()
            && !matches!(args.command, Commands::Init(_))
            && let Some(refusal) = interrupted_conversion_refusal(storage)
        {
            return Err(refusal);
        }
        if preflight.storage.is_some() {
            // Read-only commands (hash-object without --write, verify-pack) must
            // never migrate the on-disk schema through a config/filter read.
            crate::internal::db::set_schema_upgrade_allowed(preflight.upgrade_schema);
        }
        if let Some(storage) = preflight.storage.as_deref() {
            if preflight.set_hash_kind {
                if preflight.upgrade_schema {
                    // Opening the pooled connection here auto-applies any pending
                    // schema migrations (see `db::establish_connection`), so an
                    // older repository is brought up to date transparently.
                    set_local_hash_kind_for_storage(storage).await?;
                    repair_pending_object_index_updates_before_command(
                        storage,
                        require_complete_object_index,
                    )
                    .await?;
                } else {
                    set_local_hash_kind_for_storage_without_schema_guard(storage).await?;
                }
            }
            if let Commands::Reset(reset_args) = &args.command {
                command::reset::validate_core_bare_preflight(reset_args).await?;
            }
            enforce_global_bare_worktree_guard(&args.command, &argv, &root_cmd, &grep_resolution)?;
            let recovery_gitdir = crate::internal::worktree_scope::WorktreeScope::request_scope()
                .map(|scope| scope.gitdir)
                .unwrap_or_else(|| storage.to_path_buf());
            enforce_reset_recovery_guard(&args.command, &recovery_gitdir).await?;
        } else if preflight.set_hash_kind {
            set_hash_kind(HashKind::Sha1);
        }
        // W3-s3 (§C.6.1): a legacy-symlink worktree shares main's HEAD/index —
        // read commands keep working (no regression), but worktree-state
        // mutations here would silently move MAIN's scope. Refuse them with the
        // migrate hint before dispatch.
        if command_mutates_worktree_state(&args.command)
            && utils::util::is_legacy_symlink_worktree()
        {
            return Err(CliError::fatal(
            "this worktree uses the legacy shared-`.libra` symlink layout; mutating it \
             would move the MAIN worktree's HEAD/index"
                .to_string(),
        )
        // §C.13 offers "a new worktree-layout stable code OR LBR-REPO-002
        // with a dedicated detail" — LBR-REPO-003 is that dedicated layout
        // code. What it must never be is a generic "unsupported".
        .with_stable_code(utils::error::StableErrorCode::RepoStateInvalid)
        .with_hint(
            "run `libra worktree repair --migrate-layout --confirm --path <this-path>` from the \
             main worktree to migrate it to the isolated layout (read-only commands still \
             work; `--dry-run` previews it without confirmation)",
        ));
        }
        // W0 §C.4.1: a linked worktree whose `worktree_id` is missing, empty, or
        // unreadable gets a SYNTHESIZED id so it never aliases to main. That
        // fallback keeps reads honest, but it is a guess — mutating under it
        // writes HEAD/index/sequencer rows that no other process associates with
        // this worktree, and the damage is silent. Refuse the mutation once,
        // here, with a repair route. Reads and `worktree repair` still work.
        if command_mutates_worktree_state(&args.command)
            && let Some(worktree_id) = utils::util::current_worktree_id()
        {
            // UNKNOWN is not OK. `registry_knows_linked_worktree` returns `None`
            // when the registry itself cannot be read, and treating that as
            // permission to proceed is the same fail-open the rest of this card
            // spent its time removing: with a corrupt `worktrees.json` and a
            // missing `worktree_id`, a mutation writes a scoped HEAD row under a
            // synthesized identity that nothing will ever look up again.
            let detail = match command::worktree::registry_knows_linked_worktree(&worktree_id) {
                Some(true) => None,
                Some(false) => Some(format!(
                    "this linked worktree's identity '{worktree_id}' is not in the worktree \
                 registry; its `worktree_id` file is missing or corrupt, so mutating state \
                 here would write rows nothing else can find"
                )),
                None => Some(
                    "the worktree registry cannot be read, so this worktree's identity cannot be \
                 confirmed; mutating state here risks writing rows nothing else can find"
                        .to_string(),
                ),
            };
            if let Some(detail) = detail {
                return Err(CliError::fatal(detail)
                // §C.13: corrupt/missing linked worktree identity →
                // LBR-REPO-002.
                .with_stable_code(utils::error::StableErrorCode::RepoCorrupt)
                .with_hint(
                    "run `libra worktree repair --confirm --path <this-worktree-path>` from the main \
                     worktree to restore this worktree's identity from the registry \
                     (read-only commands still work)",
                ));
            }
        }
        // §C.4.3 writer-vs-deleter: hold the repository maintenance lock SHARED
        // for the whole command. A publisher and a deletion phase can then never
        // overlap, so a reference can never appear for bytes a concurrent `gc`,
        // `repack -d`, `cache evict` or `file obliterate` has already unlinked —
        // including the publications that never touch SQLite (an index entry, a
        // worktree sidecar, an agent-run manifest) and are therefore invisible to
        // a database transaction. Publishers never block each other; the cost is
        // one `flock` per command.
        let mut maintenance_lock = match preflight.storage.as_deref() {
            Some(storage) if command_holds_shared_maintenance_lock(&args.command) => Some(
                crate::internal::maintenance_lock::MaintenanceLock::shared(storage)?,
            ),
            _ => None,
        };
        // Resolve global output flags into a single config before dispatching.
        let color_explicit = args.no_color || args.color.is_some();
        let color = if args.no_color {
            "never"
        } else {
            args.color.as_deref().unwrap_or("auto")
        };
        let effective_quiet = match args.command {
            Commands::Am(ref am_args) => {
                resolve_am_quiet_from_argv(args.quiet, args.machine, am_args.no_quiet, &argv)?
            }
            Commands::SymbolicRef(_) => {
                resolve_symbolic_ref_output_quiet_from_argv(args.quiet, &argv)?
            }
            _ => args.quiet,
        };
        let output = OutputConfig::resolve(
            args.json.as_deref(),
            args.machine,
            args.no_pager,
            color,
            effective_quiet,
            args.exit_code_on_warning,
            &args.progress,
        );
        output.apply_color_override();
        utils::output::set_explicit_color(color_explicit);
        // Warnings raised from here on (including repository preflight, which
        // runs before the command itself) are delivered through the structured
        // envelope when one is being rendered, instead of onto stderr.
        utils::output::set_structured_output(output.is_json());

        // Most object-writing commands enqueue recoverable cloud-index work and
        // report terminal failures as a durable-pending warning. Import has its own
        // durable barrier and LBR-AGENT-018 partial-result contract, so it samples
        // this same counter internally and must keep that more specific outcome.
        let background_index_scope =
            utils::client_storage::ClientStorage::begin_background_index_failure_scope();
        let background_index_failures_before = background_index_scope.failure_count();
        let command_handles_background_index_failures = matches!(
            &args.command,
            Commands::Agent(command::agent::AgentArgs {
                command: command::agent::AgentSubcommand::Import(_),
                ..
            })
        );

        // Auto-upgrade check (§A.8): when `upgrade.mode=auto` (and release keys
        // exist), check for and install a newer signed release. It is fully
        // isolated — it never returns an error and never trips
        // `--exit-code-on-warning` — so it cannot affect the user's command; it
        // is inert (no I/O) until keys are provisioned. The explicit `libra
        // upgrade` command is exempt: it runs the same pipeline itself, and a
        // background install racing the interactive one would be confusing.
        // Agent hook entries are exempt too (issue #502) and were dispatched
        // above: a host-invoked callback must stay within its timeout and must
        // not touch the install directory, which may be mounted read-only.
        if !schema_doctor && !matches!(args.command, Commands::Upgrade(_) | Commands::Ui(_)) {
            run_auto_upgrade_check_hook();
        }

        // Dispatch is captured as a Result so both success and early `?` failures can
        // await the queue without blocking the caller's Tokio executor thread.
        let background_index_guard = BackgroundIndexDrainGuard::new(
            background_index_failures_before,
            command_handles_background_index_failures,
            background_index_scope,
        );

        if use_central_operation_boundary && let Commands::Commit(commit_args) = &mut args.command {
            command::commit::preflight_before_operation_boundary(commit_args).await?;
        }
        if use_central_operation_boundary && let Commands::Merge(merge_args) = &args.command {
            command::merge::preflight_before_operation_boundary(merge_args, &output).await?;
        }
        if use_central_operation_boundary && let Commands::Push(push_args) = &args.command {
            command::push::validate_cli_args(push_args, &output)?;
        }

        let remote_prune_name = match &args.command {
            Commands::Remote(command::remote::RemoteCmds::Prune {
                name,
                dry_run: false,
            }) => Some(name.clone()),
            _ => None,
        };
        let central_operation_meta = if use_central_operation_boundary
            && !matches!(
                operation_class,
                crate::internal::operation::MutationClass::ReadOnly
                    | crate::internal::operation::MutationClass::InternalWorker
            ) {
            Some(operation_metadata_for_command(&args.command, &utf8_argv).await)
        } else {
            None
        };
        let auto_maintenance_slot = std::sync::Arc::new(std::sync::Mutex::new(None));
        let no_replace_objects = args.no_replace_objects;
        let no_lazy_fetch = args.no_lazy_fetch || matches!(&args.command, Commands::Prune(_));
        let eol_config = if command_uses_worktree_eol_config(&args.command) {
            Some(command::conversion_eol_config().await?)
        } else {
            None
        };
        let raw_command_future = async {
            match args.command {
                Commands::Init(cmd_args) => {
                    let original_dir = utils::util::cur_dir();
                    let storage =
                        command::init::execute_safe_with_storage(cmd_args, &output).await?;
                    set_local_hash_kind_for_storage(&storage).await?;
                    #[cfg(test)]
                    let _cwd_lock = crate::utils::test::cwd_lock_guard();
                    env::set_current_dir(&original_dir).map_err(|e| {
                        CliError::fatal(format!(
                            "failed to restore working directory '{}': {}",
                            original_dir.display(),
                            e
                        ))
                    })?;
                }
                Commands::Clone(cmd_args) => {
                    command::clone::execute_safe(cmd_args, &output).await?
                }
                Commands::Automation(cmd_args) => {
                    command::automation::execute_safe(cmd_args, &output).await?
                }
                Commands::Sandbox(cmd_args) => {
                    command::sandbox::execute_safe(cmd_args, &output).await?
                }
                Commands::Add(cmd_args) => command::add::execute_safe(cmd_args, &output).await?,
                Commands::Rm(cmd_args) => command::remove::execute_safe(cmd_args, &output).await?,
                Commands::Restore(cmd_args) => {
                    command::restore::execute_cli_safe(cmd_args, &output).await?
                }
                Commands::Status(cmd_args) => {
                    command::status::execute_safe_with_resolution(
                        cmd_args,
                        &output,
                        Some(&status_resolution),
                    )
                    .await?
                }
                Commands::Clean(cmd_args) => {
                    command::clean::execute_safe(cmd_args, &output).await?
                }
                Commands::Stash(cmd) => command::stash::execute_safe(cmd, &output).await?,
                Commands::Lfs(cmd) => command::lfs::execute_safe(cmd, &output).await?,
                Commands::LsFiles(cmd_args) => {
                    command::ls_files::execute_safe(cmd_args, &output).await?
                }
                Commands::Log(cmd_args) => {
                    let positions = log_diff_format_positions.ok_or_else(|| {
                        CliError::fatal("failed to recover parsed `log` option order")
                            .with_stable_code(
                                crate::utils::error::StableErrorCode::InternalInvariant,
                            )
                    })?;
                    command::log::execute_safe_with_positions_and_identity_filters(
                        cmd_args,
                        &output,
                        positions,
                        log_identity_filters,
                    )
                    .await?
                }
                Commands::Logfile(cmd_args) => {
                    command::logfile::execute_safe(cmd_args, &output).await?
                }
                Commands::Upgrade(cmd_args) => {
                    command::upgrade::execute_safe(cmd_args, &output).await?
                }
                Commands::Ui(cmd_args) => command::ui::execute(cmd_args)?,
                Commands::Cache(cmd_args) => {
                    command::cache::execute_safe(cmd_args, &output).await?
                }
                Commands::Layer(cmd_args) => {
                    command::layer::execute_safe(cmd_args, &output).await?
                }
                Commands::File(cmd_args) => command::file::execute_safe(cmd_args, &output).await?,
                Commands::Alternates(cmd_args) => {
                    command::alternates::execute_safe(cmd_args, &output).await?
                }
                Commands::Deps(cmd_args) => command::deps::execute_safe(cmd_args, &output).await?,
                Commands::Hydrate(cmd_args) => {
                    command::hydrate::execute_safe(cmd_args, &output).await?
                }
                #[cfg(feature = "fastcdc")]
                Commands::Media(cmd_args) => {
                    command::media::execute_safe(cmd_args, &output).await?
                }
                Commands::SparseView(cmd_args) => {
                    command::sparse_view::execute_safe(cmd_args, &output).await?
                }
                Commands::SparseCheckout(cmd_args) => {
                    command::sparse_checkout::execute_safe(cmd_args, &output).await?
                }
                Commands::Metadata(cmd_args) => {
                    command::metadata::execute_safe(cmd_args, &output).await?
                }
                Commands::Memory(cmd_args) => {
                    command::memory::execute_safe(cmd_args, &output).await?
                }
                Commands::Dirty(cmd_args) => {
                    command::dirty::execute_safe(cmd_args, &output).await?
                }
                Commands::Auth(cmd_args) => command::auth::execute_safe(cmd_args, &output).await?,
                Commands::Login(cmd_args) => command::account::login(cmd_args, &output).await?,
                Commands::Whoami(cmd_args) => command::account::whoami(cmd_args, &output).await?,
                Commands::Logout(cmd_args) => command::account::logout(cmd_args, &output).await?,
                Commands::Revision(cmd_args) => {
                    command::revision::execute_safe(cmd_args, &output).await?
                }
                Commands::Service(cmd_args) => {
                    command::service::execute_safe(cmd_args, &output).await?
                }
                Commands::Shortlog(cmd_args) => {
                    command::shortlog::execute_safe(cmd_args, &output).await?
                }
                Commands::Show(cmd_args) => command::show::execute_safe(cmd_args, &output).await?,
                Commands::ShowRef(cmd_args) => {
                    command::show_ref::execute_safe(cmd_args, &output).await?
                }
                Commands::ShowBranch(cmd_args) => {
                    command::show_branch::execute_safe(cmd_args, &output).await?
                }
                Commands::FormatPatch(cmd_args) => {
                    command::format_patch::execute_safe(cmd_args, &output).await?
                }
                Commands::Am(cmd_args) => command::am::execute_safe(cmd_args, &output).await?,
                Commands::Mailinfo(cmd_args) => {
                    command::mailinfo::execute_safe(cmd_args, &output).await?
                }
                Commands::ForEachRef(cmd_args) => {
                    command::for_each_ref::execute_safe(cmd_args, &output).await?
                }
                Commands::LsRemote(cmd_args) => {
                    command::ls_remote::execute_safe(cmd_args, &output).await?
                }
                Commands::LsTree(cmd_args) => {
                    command::ls_tree::execute_safe(cmd_args, &output).await?
                }
                Commands::SymbolicRef(cmd_args) => {
                    command::symbolic_ref::execute_safe(cmd_args, &output).await?
                }
                Commands::Var(cmd_args) => command::var::execute_safe(cmd_args, &output).await?,
                Commands::Branch(cmd_args) => {
                    command::branch::execute_safe(cmd_args, &output).await?
                }
                Commands::Tag(cmd_args) => command::tag::execute_safe(cmd_args, &output).await?,
                Commands::Commit(cmd_args) => {
                    command::commit::execute_safe(cmd_args, &output).await?
                }
                Commands::Switch(cmd_args) => {
                    command::switch::execute_safe(cmd_args, &output).await?
                }
                Commands::Rebase(cmd_args) => {
                    command::rebase::execute_safe(cmd_args, &output).await?
                }
                Commands::Merge(cmd_args) => {
                    command::merge::execute_safe(cmd_args, &output).await?
                }
                Commands::Mergetool(cmd_args) => {
                    command::mergetool::execute_safe(cmd_args, &output).await?
                }
                Commands::MergeFile(cmd_args) => {
                    command::merge_file::execute_safe(cmd_args, &output).await?
                }
                Commands::MergeTree(cmd_args) => {
                    command::merge_tree::execute_safe(cmd_args, &output).await?
                }
                Commands::MergeBase(cmd_args) => {
                    command::merge_base::execute_safe(cmd_args, &output).await?
                }
                Commands::FmtMergeMsg(cmd_args) => {
                    command::fmt_merge_msg::execute_safe(cmd_args, &output).await?
                }
                Commands::Apply(cmd_args) => {
                    command::apply::execute_safe(cmd_args, &output).await?
                }
                Commands::DiffTree(cmd_args) => {
                    command::diff_plumbing::execute_tree_safe(cmd_args, &output).await?
                }
                Commands::DiffIndex(cmd_args) => {
                    command::diff_plumbing::execute_index_safe(cmd_args, &output).await?
                }
                Commands::DiffFiles(cmd_args) => {
                    command::diff_plumbing::execute_files_safe(cmd_args, &output).await?
                }
                Commands::DiffPairs(cmd_args) => {
                    command::diff_pairs::execute_safe(cmd_args, &output).await?
                }
                Commands::Credential(cmd_args) => {
                    command::credential::execute_safe(cmd_args, &output).await?
                }
                Commands::Rerere(cmd_args) => {
                    command::rerere::execute_safe(cmd_args, &output).await?
                }
                Commands::Reset(cmd_args) => {
                    command::reset::execute_safe(cmd_args, &output).await?
                }
                Commands::RevParse(cmd_args) => {
                    command::rev_parse::execute_safe(cmd_args, &output).await?
                }
                Commands::RevList(cmd_args) => {
                    command::rev_list::execute_safe(cmd_args, &output).await?
                }
                Commands::Mv(cmd_args) => command::mv::execute_safe(cmd_args, &output).await?,
                Commands::Describe(cmd_args) => {
                    command::describe::execute_safe(cmd_args, &output).await?
                }
                Commands::NameRev(cmd_args) => {
                    command::name_rev::execute_safe(cmd_args, &output).await?
                }
                Commands::Notes(cmd_args) => {
                    command::notes::execute_safe(cmd_args, &output, &utf8_argv).await?
                }
                Commands::CherryPick(cmd_args) => {
                    command::cherry_pick::execute_safe(cmd_args, &output).await?
                }
                Commands::Push(cmd_args) => command::push::execute_safe(cmd_args, &output).await?,
                Commands::CatFile(cmd_args) => {
                    command::cat_file::execute_safe(cmd_args, &output).await?
                }
                Commands::CheckIgnore(cmd_args) => {
                    command::check_ignore::execute_safe(cmd_args, &output).await?
                }
                Commands::CheckAttr(cmd_args) => {
                    command::check_attr::execute_safe(cmd_args, &output).await?
                }
                Commands::CheckMailmap(cmd_args) => {
                    command::check_mailmap::execute_safe(cmd_args, &output).await?
                }
                Commands::FastExport(cmd_args) => {
                    command::fast_export::execute_safe(cmd_args, &output).await?
                }
                Commands::Bundle(cmd_args) => {
                    command::bundle::execute_safe(cmd_args, &output).await?
                }
                Commands::FastImport(cmd_args) => {
                    command::fast_import::execute_safe(cmd_args, &output).await?
                }
                Commands::Completions(cmd_args) => {
                    command::completions::execute_safe(cmd_args, Cli::command(), &output)?
                }
                Commands::Version(cmd_args) => command::version::execute_safe(cmd_args)?,
                Commands::WriteTree(cmd_args) => {
                    command::write_tree::execute_safe(cmd_args, &output).await?
                }
                Commands::Mktree(cmd_args) => {
                    command::mktree::execute_safe(cmd_args, &output).await?
                }
                Commands::Mktag(cmd_args) => {
                    command::mktag::execute_safe(cmd_args, &output).await?
                }
                Commands::CommitTree(cmd_args) => {
                    command::commit_tree::execute_safe(cmd_args, &output).await?
                }
                Commands::ReadTree(cmd_args) => {
                    command::read_tree::execute_safe(cmd_args, &output).await?
                }
                Commands::CheckoutIndex(cmd_args) => {
                    command::checkout_index::execute_safe(cmd_args, &output).await?
                }
                Commands::UpdateIndex(cmd_args) => {
                    command::update_index::execute_safe(cmd_args, &output).await?
                }
                Commands::UpdateRef(cmd_args) => {
                    command::update_ref::execute_safe(cmd_args, &output).await?
                }
                Commands::Archive(cmd_args) => {
                    command::archive::execute_safe_with_projection(
                        cmd_args,
                        archive_projection.is_archive.then_some(&archive_projection),
                        &output,
                    )
                    .await?
                }
                Commands::HashObject(cmd_args) => {
                    command::hash_object::execute_safe(cmd_args, &output).await?
                }
                Commands::VerifyCommit(cmd_args) => {
                    command::verify_commit::execute_safe(cmd_args, &output).await?
                }
                Commands::VerifyPack(cmd_args) => {
                    command::verify_pack::execute_safe(cmd_args, &output).await?
                }
                Commands::CountObjects(cmd_args) => {
                    command::count_objects::execute_safe(cmd_args, &output).await?
                }
                Commands::IndexPack(cmd_args) => {
                    command::index_pack::execute_safe(cmd_args, &output)?
                }
                Commands::PackObjects(cmd_args) => {
                    command::pack_objects::execute_safe(cmd_args, &output).await?
                }
                Commands::MultiPackIndex(cmd_args) => {
                    command::multi_pack_index::execute_safe(cmd_args, &output).await?
                }
                Commands::ReceivePack(cmd_args) => {
                    command::receive_pack::execute_safe(
                        cmd_args,
                        args.namespace.as_deref(),
                        &output,
                    )
                    .await?
                }
                Commands::UploadPack(cmd_args) => {
                    command::upload_pack::execute_safe(cmd_args, args.namespace.as_deref(), &output)
                        .await?
                }
                Commands::Fetch(cmd_args) => {
                    // Git runs auto-maintenance after a successful fetch. The
                    // command-level shared hold is released first so `gc` can take
                    // its own maintenance lock.
                    let auto_gc = !cmd_args.dry_run && !cmd_args.no_auto_gc;
                    command::fetch::execute_safe(cmd_args, &output).await?;
                    if auto_gc {
                        maintenance_lock.take();
                        command::gc::run_auto_maintenance(&output).await;
                    }
                }
                Commands::Fsck(cmd_args) => command::fsck::execute_safe(cmd_args, &output).await?,
                Commands::Gc(cmd_args) => command::gc::execute_safe(cmd_args, &output).await?,
                Commands::Prune(cmd_args) => {
                    command::prune::execute_safe(cmd_args, &output).await?
                }
                Commands::Maintenance(cmd_args) => {
                    command::maintenance::execute_safe(cmd_args, &output).await?
                }
                Commands::Repack(cmd_args) => {
                    command::repack::execute_safe(cmd_args, &output).await?
                }
                Commands::PackRefs(cmd_args) => {
                    command::pack_refs::execute_safe(cmd_args, &output).await?
                }
                Commands::CommitGraph(cmd_args) => {
                    command::commit_graph::execute_safe(cmd_args, &output).await?
                }
                Commands::Diff(cmd_args) => command::diff::execute_safe(cmd_args, &output).await?,
                Commands::RangeDiff(cmd_args) => {
                    command::range_diff::execute_safe(cmd_args, &output).await?
                }
                Commands::Grep(cmd_args) => {
                    command::grep::execute_safe_with_resolution(
                        cmd_args,
                        &output,
                        grep_resolution.is_grep.then_some(&grep_resolution),
                        color_explicit,
                    )
                    .await?
                }
                Commands::Blame(cmd_args) => {
                    command::blame::execute_safe(cmd_args, &output).await?
                }
                Commands::Revert(cmd_args) => {
                    command::revert::execute_safe(cmd_args, &output).await?
                }
                Commands::Replace(cmd_args) => {
                    command::replace::execute_safe(cmd_args, &output).await?
                }
                Commands::Remote(cmd) => command::remote::execute_safe(cmd, &output).await?,
                Commands::Open(cmd_args) => command::open::execute_safe(cmd_args, &output).await?,
                Commands::Pull(cmd_args) => command::pull::execute_safe(cmd_args, &output).await?,
                Commands::Config(cmd_args) => {
                    command::config::execute_safe(cmd_args, &output).await?
                }
                Commands::Checkout(cmd_args) => {
                    command::checkout::execute_safe(cmd_args, &output).await?
                }
                Commands::Reflog(cmd_args) => {
                    command::reflog::execute_safe(cmd_args, &output).await?
                }
                Commands::Op(cmd_args) => command::op::execute_safe(cmd_args, &output).await?,
                Commands::Worktree(cmd_args) => {
                    command::worktree::execute_safe(cmd_args, &output).await?
                }
                Commands::Submodule(cmd_args) => {
                    command::submodule::execute_safe(cmd_args, &output).await?
                }
                Commands::Cloud(cmd_args) => {
                    command::cloud::execute_safe(cmd_args, &output).await?
                }
                Commands::Mega2(cmd_args) => {
                    command::mega2::execute_safe(cmd_args, &output).await?
                }
                Commands::Agent(cmd_args) => {
                    command::agent::execute_safe(cmd_args, &output, None).await?
                }
                Commands::Review(cmd_args) => {
                    command::agent::review::execute_safe(cmd_args, &output).await?
                }
                Commands::Investigate(cmd_args) => {
                    command::agent::investigate::execute_safe(cmd_args, &output).await?
                }
                Commands::Hooks(cmd_args) => {
                    command::hooks::execute_safe(cmd_args, &output, None).await?
                }
                Commands::Bisect(bisect_cmd) => {
                    command::bisect::execute_safe(bisect_cmd, &output).await?
                }
            }
            Ok(())
        };
        let raw_command_future = Box::pin(raw_command_future);
        let raw_command_future = async move {
            match eol_config {
                Some(config) => {
                    crate::utils::worktree_conversion::with_eol_config(config, raw_command_future)
                        .await
                }
                None => raw_command_future.await,
            }
        };
        let command_future = Box::pin(libra_core::utils::util::with_lazy_fetch_suppressed_if(
            no_lazy_fetch,
            libra_core::internal::replace::with_peel_suppressed_if(
                no_replace_objects,
                command::commit::with_auto_maintenance_request_slot(
                    auto_maintenance_slot.clone(),
                    raw_command_future,
                ),
            ),
        ));
        let command_result: CliResult<()> = if let Some(scope) =
            crate::internal::worktree_scope::WorktreeScope::request_scope()
            && !matches!(
                operation_class,
                crate::internal::operation::MutationClass::ReadOnly
                    | crate::internal::operation::MutationClass::InternalWorker
            )
            && use_central_operation_boundary
        {
            let meta = central_operation_meta.ok_or_else(|| {
                CliError::fatal("internal error: missing central operation metadata")
            })?;
            let outcome = crate::internal::operation::run_with_operation(
                &scope,
                meta,
                operation_class,
                |_txn| async move {
                    command_future
                        .await
                        .map_err(crate::internal::operation::OperationError::Cli)
                },
            )
            .await;
            match outcome {
                Ok(_) => Ok(()),
                Err(crate::internal::operation::OperationError::Cli(error)) => Err(error),
                Err(error) => Err(operation_error_to_cli(error, remote_prune_name.as_deref())),
            }
        } else {
            command_future.await
        };

        background_index_guard.finish(command_result.is_err()).await;

        command_result?;

        // ADR-CS-03 (CS-25a / CS-25i / CS-25e / CS-25b): Release the
        // command-level shared maintenance lock before spawning post-commit
        // automatic maintenance so the child `maintenance run --auto` can
        // immediately acquire `MaintenanceLock::exclusive` without deadlocking
        // against its parent. `run_with_operation` has already finished, so
        // `ScopeLease` is released too.
        let pending_auto_maintenance = auto_maintenance_slot
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(request) = pending_auto_maintenance {
            maintenance_lock.take();
            run_post_commit_auto_maintenance(request).await;
        }

        // Check only after the queue outcome has been recorded, so
        // --exit-code-on-warning also covers durable pending index repair.
        if output.exit_code_on_warning && utils::output::warning_was_emitted() {
            return Err(CliError::failure("command completed with warnings")
                .with_stable_code(utils::error::StableErrorCode::WarningEmitted));
        }

        Ok(())
    });
    if cli_config_overrides.is_empty() {
        crate::internal::config::with_cli_config_override_lease(None, dispatch_future).await
    } else {
        crate::internal::config::with_cli_config_overrides(
            std::sync::Arc::new(cli_config_overrides),
            dispatch_future,
        )
        .await
    }
}

/// Commands whose worktree reads or writes can invoke EOL conversion.
fn command_uses_worktree_eol_config(command: &Commands) -> bool {
    matches!(
        command,
        Commands::Clone(_)
            | Commands::Status(_)
            | Commands::Add(_)
            | Commands::Rm(_)
            | Commands::Mv(_)
            | Commands::Restore(_)
            | Commands::Stash(_)
            | Commands::Lfs(_)
            | Commands::Worktree(_)
            | Commands::Hydrate(_)
            | Commands::SparseCheckout(_)
            | Commands::Am(_)
            | Commands::Diff(_)
            | Commands::DiffIndex(_)
            | Commands::DiffFiles(_)
            | Commands::ReadTree(_)
            | Commands::CheckoutIndex(_)
            | Commands::UpdateIndex(_)
            | Commands::Commit(_)
            | Commands::Switch(_)
            | Commands::Checkout(_)
            | Commands::Merge(_)
            | Commands::Mergetool(_)
            | Commands::Apply(_)
            | Commands::Rebase(_)
            | Commands::Reset(_)
            | Commands::CherryPick(_)
            | Commands::Pull(_)
            | Commands::Revert(_)
    )
}

const TEST_ENV_SENTINEL: &str = "LIBRA_TEST";
const TEST_MAINTENANCE_SPAWN_PROGRAM_ENV: &str = "LIBRA_TEST_MAINTENANCE_SPAWN_PROGRAM";

/// Decide whether post-commit automatic maintenance is enabled according to
/// Git `run-command.c:1961-1966` (`ADR-CS-03` / `CS-25a`).
///
/// - If `maintenance.auto` is configured, its boolean value decides (ignoring
///   `gc.auto`).
/// - Otherwise, enabled iff `gc.auto` is unset or parses to an integer `> 0`.
async fn is_post_commit_auto_maintenance_enabled() -> bool {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, parse_git_config_int,
        read_cascaded_config_value_strict,
    };

    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "maintenance.auto")
        .await
    {
        Ok(Some(raw)) => match parse_git_config_bool(&raw) {
            Some(enabled) => return enabled,
            None => {
                tracing::debug!(
                    value = %raw,
                    "ignoring invalid boolean value for maintenance.auto during post-commit auto-maintenance"
                );
                return false;
            }
        },
        Ok(None) => {}
        Err(err) => {
            tracing::debug!(
                error = %format!("{err:#}"),
                "failed to read maintenance.auto during post-commit auto-maintenance"
            );
            return false;
        }
    }

    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "gc.auto").await {
        Ok(Some(raw)) => {
            let normalized = raw.trim().to_ascii_lowercase();
            match parse_git_config_int(&normalized) {
                Some(threshold) => threshold > 0,
                None => {
                    tracing::debug!(
                        value = %raw,
                        "ignoring invalid integer value for gc.auto during post-commit auto-maintenance"
                    );
                    false
                }
            }
        }
        Ok(None) => true,
        Err(err) => {
            tracing::debug!(
                error = %format!("{err:#}"),
                "failed to read gc.auto during post-commit auto-maintenance"
            );
            false
        }
    }
}

/// Resolve whether post-commit automatic maintenance should pass `--detach` or
/// `--no-detach`, following Git `run-command.c:1974-1982` (`CS-25a`, `CS-25i`,
/// `CS-25e`):
///
/// 1. `maintenance.autoDetach` (wins when configured)
/// 2. `gc.autoDetach` (fallback when `maintenance.autoDetach` is unset)
/// 3. default `true` (`--detach`)
async fn resolve_post_commit_auto_detach() -> bool {
    use crate::internal::config::{
        LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict,
    };

    match read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "maintenance.autoDetach",
    )
    .await
    {
        Ok(Some(raw)) => {
            if let Some(detach) = parse_git_config_bool(&raw) {
                return detach;
            }
            tracing::debug!(
                value = %raw,
                "ignoring invalid boolean value for maintenance.autoDetach during post-commit auto-maintenance"
            );
            return true;
        }
        Ok(None) => {}
        Err(err) => {
            tracing::debug!(
                error = %format!("{err:#}"),
                "failed to read maintenance.autoDetach during post-commit auto-maintenance"
            );
        }
    }

    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "gc.autoDetach").await
    {
        Ok(Some(raw)) => {
            if let Some(detach) = parse_git_config_bool(&raw) {
                return detach;
            }
            tracing::debug!(
                value = %raw,
                "ignoring invalid boolean value for gc.autoDetach during post-commit auto-maintenance"
            );
        }
        Ok(None) => {}
        Err(err) => {
            tracing::debug!(
                error = %format!("{err:#}"),
                "failed to read gc.autoDetach during post-commit auto-maintenance"
            );
        }
    }

    true
}

fn resolve_auto_maintenance_program_from(
    test_sentinel: Option<&str>,
    override_program: Option<&std::ffi::OsStr>,
) -> std::io::Result<std::path::PathBuf> {
    if test_sentinel == Some("1")
        && let Some(program) = override_program
        && !program.is_empty()
    {
        return Ok(std::path::PathBuf::from(program));
    }
    std::env::current_exe()
}

fn resolve_auto_maintenance_program() -> std::io::Result<std::path::PathBuf> {
    resolve_auto_maintenance_program_from(
        std::env::var(TEST_ENV_SENTINEL).ok().as_deref(),
        std::env::var_os(TEST_MAINTENANCE_SPAWN_PROGRAM_ENV).as_deref(),
    )
}

fn build_auto_maintenance_command_args(
    git_dir: Option<&Path>,
    work_tree: Option<&Path>,
    bare: bool,
    config_overrides: Option<&crate::internal::config::CliConfigOverrides>,
    quiet: bool,
    detach: bool,
) -> (Vec<std::ffi::OsString>, [&'static str; 5]) {
    let quiet_flag = if quiet { "--quiet" } else { "--no-quiet" };
    let detach_flag = if detach { "--detach" } else { "--no-detach" };
    let git_args = ["maintenance", "run", "--auto", quiet_flag, detach_flag];

    let mut args = Vec::with_capacity(git_args.len() + 8);
    if let Some(git_dir) = git_dir {
        args.push(std::ffi::OsString::from("--git-dir"));
        args.push(git_dir.as_os_str().to_os_string());
    }
    if let Some(work_tree) = work_tree {
        args.push(std::ffi::OsString::from("--work-tree"));
        args.push(work_tree.as_os_str().to_os_string());
    }
    if bare {
        args.push(std::ffi::OsString::from("--bare"));
    }
    if let Some(overrides) = config_overrides {
        for entry in overrides.entries() {
            if !command::maintenance::is_safe_maintenance_forwarded_config_key(&entry.raw_key) {
                continue;
            }
            args.push(std::ffi::OsString::from("-c"));
            args.push(std::ffi::OsString::from(format!(
                "{}={}",
                entry.raw_key, entry.value
            )));
        }
    }
    for arg in git_args {
        args.push(std::ffi::OsString::from(arg));
    }
    (args, git_args)
}

/// Spawn `libra maintenance run --auto` after a successful non-preview commit
/// (`ADR-CS-03`, `CS-25a`, `CS-25i`, `CS-25e`).
///
/// Mirrors Git `builtin/commit.c:1965`: neither spawn failure nor a non-zero
/// maintenance exit status ever propagates to `libra commit`'s exit code.
async fn run_post_commit_auto_maintenance(request: command::commit::AutoMaintenanceRequest) {
    if !is_post_commit_auto_maintenance_enabled().await {
        return;
    }

    let detach = resolve_post_commit_auto_detach().await;
    let program = match resolve_auto_maintenance_program() {
        Ok(program) => program,
        Err(err) => {
            tracing::debug!(
                error = %err,
                "failed to resolve executable for post-commit auto-maintenance"
            );
            return;
        }
    };

    let overrides = crate::internal::config::current_cli_config_overrides();
    let (cmd_args, git_args) = build_auto_maintenance_command_args(
        crate::utils::util::global_git_dir_override(),
        crate::utils::util::global_work_tree_override(),
        crate::utils::util::global_bare_context_active(),
        overrides.as_deref(),
        request.quiet,
        detach,
    );

    let mut cmd = std::process::Command::new(&program);
    if let Ok(cwd) = std::env::current_dir() {
        cmd.current_dir(cwd);
    }
    cmd.args(cmd_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
    }

    if let Err(err) = utils::trace2::run_traced_git_child(&mut cmd, &git_args) {
        tracing::debug!(
            program = %program.display(),
            error = %err,
            "post-commit auto-maintenance subprocess failed to spawn"
        );
    }
}

fn operation_error_to_cli(
    error: crate::internal::operation::OperationError,
    remote_prune_name: Option<&str>,
) -> CliError {
    match &error {
        crate::internal::operation::OperationError::ResetRecoveryPending {
            op_id,
            manifest_path,
        } => {
            return CliError::conflict(error.to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
                .with_detail("operation_id", op_id.clone())
                .with_detail("manifest_path", manifest_path.display().to_string());
        }
        crate::internal::operation::OperationError::LeaseBusy { scope_key, path } => {
            return CliError::conflict(error.to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
                .with_detail("scope_key", scope_key.clone())
                .with_detail("lock_path", path.clone());
        }
        crate::internal::operation::OperationError::WorktreeDetached { gitdir } => {
            return CliError::conflict(error.to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
                .with_detail("gitdir", gitdir.display().to_string());
        }
        _ => {}
    }
    let detail = error.to_string();
    let lower = detail.to_ascii_lowercase();
    // ADR-IN-02 (#473): corrupt stored repository metadata (a reference row or
    // `core.objectformat` that cannot be parsed) is repository corruption, not
    // an internal bug — report it with LBR-REPO-002 so scripts see a repo-state
    // failure instead of LBR-INTERNAL-001.
    if lower.contains("stored branch reference")
        && (lower.contains("is corrupt") || lower.contains("unsupported repository object format"))
    {
        return CliError::fatal(detail)
            .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt);
    }
    if lower.contains("failed to register its cloud object-index repair marker")
        || lower.contains("object-index repair lock")
        || lower.contains("readonly database")
        || lower.contains("read-only database")
        || lower.contains("database is locked")
        || lower.contains("verify redb write access before repair")
        || (lower.contains("storage i/o failure")
            && (lower.contains("permissiondenied") || lower.contains("permission denied")))
    {
        let message = remote_prune_name.map_or_else(
            || detail.clone(),
            |name| format!("failed to prune remote-tracking branch for remote '{name}': {detail}"),
        );
        return CliError::fatal(message)
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed);
    }
    CliError::fatal(detail)
}

const BACKGROUND_INDEX_DRAIN_BUDGET_SECS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DrainWarningPlan {
    timeout: Option<u64>,
    failures: Option<usize>,
}

fn drain_warning_plan(
    state: command::cloud::CloudBackupConfiguration,
    drained: bool,
    new_failures: usize,
    command_handles_failures: bool,
) -> DrainWarningPlan {
    if command_handles_failures {
        return DrainWarningPlan {
            timeout: None,
            failures: None,
        };
    }
    match state {
        command::cloud::CloudBackupConfiguration::NotConfigured => DrainWarningPlan {
            timeout: None,
            failures: None,
        },
        command::cloud::CloudBackupConfiguration::Configured
        | command::cloud::CloudBackupConfiguration::PartiallyConfigured
        | command::cloud::CloudBackupConfiguration::Unknown => DrainWarningPlan {
            timeout: (!drained).then_some(BACKGROUND_INDEX_DRAIN_BUDGET_SECS),
            failures: (new_failures > 0).then_some(new_failures),
        },
    }
}

fn emit_background_index_drain_diagnostics(
    state: command::cloud::CloudBackupConfiguration,
    drained: bool,
    new_failures: usize,
    command_handles_failures: bool,
) {
    if command_handles_failures || (drained && new_failures == 0) {
        return;
    }
    let plan = drain_warning_plan(state, drained, new_failures, command_handles_failures);
    if matches!(
        state,
        command::cloud::CloudBackupConfiguration::NotConfigured
    ) {
        let timed_out = !drained;
        tracing::warn!(
            target: "libra::object_index_drain",
            failed_objects = new_failures,
            timed_out,
            "local object-index updates remain queued for retry (failed_objects={new_failures}, timed_out={timed_out}); cloud backup is not configured"
        );
        return;
    }
    if matches!(state, command::cloud::CloudBackupConfiguration::Unknown) {
        tracing::warn!(
            target: "libra::object_index_drain",
            failed_objects = new_failures,
            timed_out = !drained,
            "cloud backup configuration probe returned Unknown; failing open with post-envelope warnings"
        );
    }
    if let Some(budget_secs) = plan.timeout {
        // Post-envelope: the command (and any JSON envelope) already
        // rendered — stderr is the only channel left (§B.5).
        utils::error::emit_post_envelope_warning(format!(
            "cloud object-index updates did not drain within {budget_secs} seconds; their durable repair markers remain pending and the next repository command will retry them"
        ));
    }
    if let Some(count) = plan.failures {
        // Post-envelope: the command's envelope has already rendered, so this
        // must reach stderr in every output mode or an --exit-code-on-warning
        // exit 9 would have no visible reason (§B.5).
        utils::error::emit_post_envelope_warning(format!(
            "{count} cloud object-index update(s) remain in the durable repair queue; the next repository command will retry them, and `libra cloud sync` will fail closed until repair succeeds"
        ));
    }
}

async fn finish_background_index_drain_with_probe<F, Fut>(
    drained: bool,
    failures_before: usize,
    failures_after: usize,
    command_handles_failures: bool,
    probe: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = command::cloud::CloudBackupConfiguration>,
{
    let new_failures = failures_after.saturating_sub(failures_before);
    if command_handles_failures || (drained && new_failures == 0) {
        return;
    }
    let state = probe().await;
    emit_background_index_drain_diagnostics(state, drained, new_failures, command_handles_failures);
}

fn emit_failed_command_background_index_drain_diagnostics(
    drained: bool,
    failures_before: usize,
    failures_after: usize,
    command_handles_failures: bool,
) {
    let new_failures = failures_after.saturating_sub(failures_before);
    if !command_handles_failures && (!drained || new_failures > 0) {
        tracing::warn!(
            target: "libra::object_index_drain",
            failed_objects = new_failures,
            timed_out = !drained,
            "command already failed; suppressing post-envelope cloud object-index stderr warning so the CLI error envelope stays intact; durable repair markers remain pending for the next repository command"
        );
    }
}

struct BackgroundIndexDrainGuard {
    failures_before: usize,
    command_handles_failures: bool,
    failure_scope: utils::client_storage::BackgroundIndexFailureScope,
}

impl BackgroundIndexDrainGuard {
    fn new(
        failures_before: usize,
        command_handles_failures: bool,
        failure_scope: utils::client_storage::BackgroundIndexFailureScope,
    ) -> Self {
        Self {
            failures_before,
            command_handles_failures,
            failure_scope,
        }
    }

    async fn finish(self, command_failed: bool) {
        const DRAIN_BUDGET: Duration = Duration::from_secs(BACKGROUND_INDEX_DRAIN_BUDGET_SECS);
        #[cfg(debug_assertions)]
        if let Ok(path) = std::env::var("LIBRA_TEST_OBJECT_INDEX_GENERATION_LOCK_COUNT_PATH") {
            // Debug-build test hook for M-BATCH B1: report how many repository-wide
            // generation lock acquisitions this invocation made.
            let count = utils::client_storage::generation_lock_acquisition_count();
            let _ = std::fs::write(path, count.to_string());
        }
        let drained = utils::client_storage::ClientStorage::wait_for_background_tasks_until(
            Instant::now() + DRAIN_BUDGET,
        )
        .await;
        if command_failed {
            emit_failed_command_background_index_drain_diagnostics(
                drained,
                self.failures_before,
                self.failure_scope.failure_count(),
                self.command_handles_failures,
            );
            return;
        }
        finish_background_index_drain_with_probe(
            drained,
            self.failures_before,
            self.failure_scope.failure_count(),
            self.command_handles_failures,
            command::cloud::cloud_backup_configuration,
        )
        .await;
    }
}

#[cfg(test)]
fn report_background_index_update_outcome(
    failures_before: usize,
    failures_after: usize,
    command_handles_failures: bool,
    state: command::cloud::CloudBackupConfiguration,
) {
    let new_failures = failures_after.saturating_sub(failures_before);
    emit_background_index_drain_diagnostics(state, true, new_failures, command_handles_failures);
}

#[cfg(test)]
mod tests {
    use serial_test::serial;

    use super::*;

    #[test]
    fn operation_lease_busy_maps_to_retryable_conflict() {
        let error = operation_error_to_cli(
            crate::internal::operation::OperationError::LeaseBusy {
                scope_key: "repo-id:".to_string(),
                path: ".libra/info/operation-v2.lock".to_string(),
            },
            None,
        );
        assert_eq!(
            error.stable_code(),
            crate::utils::error::StableErrorCode::ConflictOperationBlocked
        );
        let rendered = error.to_string();
        assert!(rendered.contains("already held"), "{rendered}");
        assert!(rendered.contains("operation-v2.lock"), "{rendered}");
        assert!(rendered.contains("wait"), "{rendered}");
        assert!(!rendered.contains("LBR-INTERNAL-001"), "{rendered}");
    }

    #[tokio::test]
    #[serial(cwd)]
    async fn operation_class_for_command_branch_matrix() {
        use crate::{internal::operation::MutationClass, utils::test};

        let repo = tempfile::tempdir().expect("temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = test::ChangeDirGuard::new(repo.path());

        crate::command::commit::execute(crate::command::commit::CommitArgs {
            message: Some("base".to_string()),
            allow_empty: true,
            disable_pre: true,
            no_verify: true,
            ..Default::default()
        })
        .await;

        let current = match crate::internal::head::Head::current().await {
            crate::internal::head::Head::Branch(name) => name,
            crate::internal::head::Head::Detached(_) => panic!("expected a named branch"),
        };
        crate::internal::config::ConfigKv::set(
            &format!("branch.{current}.remote"),
            "origin",
            false,
        )
        .await
        .expect("set remote");
        crate::internal::config::ConfigKv::set(&format!("branch.{current}.merge"), "main", false)
            .await
            .expect("set merge");
        crate::internal::branch::Branch::update_branch(
            "other",
            &{
                crate::internal::head::Head::current_commit()
                    .await
                    .expect("HEAD commit")
                    .to_string()
            },
            None,
        )
        .await
        .expect("create other");

        let cases: &[(&[&str], MutationClass)] = &[
            (&["libra", "branch"], MutationClass::ReadOnly),
            (&["libra", "branch", "-l"], MutationClass::ReadOnly),
            (&["libra", "branch", "-r"], MutationClass::ReadOnly),
            (&["libra", "branch", "-a"], MutationClass::ReadOnly),
            (&["libra", "branch", "-v"], MutationClass::ReadOnly),
            (
                &["libra", "branch", "--show-current"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--contains", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--no-contains", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--merged", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--no-merged", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--points-at", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--sort=-committerdate"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--format=%(refname)"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "branch", "--column=always"],
                MutationClass::ReadOnly,
            ),
            (&["libra", "branch", "--no-column"], MutationClass::ReadOnly),
            (
                &["libra", "branch", "--ignore-case"],
                MutationClass::ReadOnly,
            ),
            // Idempotent `-u` on current branch (already tracks origin/main).
            (
                &["libra", "branch", "-u", "origin/main"],
                MutationClass::ReadOnly,
            ),
            // Same upstream against another branch remains a mutation (drift fix).
            (
                &["libra", "branch", "-u", "origin/main", "other"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "branch", "feature"], MutationClass::RepoMutation),
            (
                &["libra", "branch", "-d", "feature"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "-D", "feature"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "-m", "a", "b"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "-c", "a", "b"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "-C", "a", "b"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "--unset-upstream"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "--edit-description"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "diff", "main"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "branch", "reset", "feature", "HEAD"],
                MutationClass::RepoMutation,
            ),
        ];

        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {:?}: {e}", argv);
            });
            let got = operation_class_for_command(&cli.command, cli.quiet || cli.machine).await;
            assert_eq!(got, *expected, "operation class for {argv:?}");
        }
    }

    /// ADR-CO-05 (#483): every preview invocation is ReadOnly, so it publishes
    /// no Operation Log snapshot object; the scope census is unchanged
    /// (Worktree/Repository), keeping the maintenance lock and legacy-worktree
    /// refusal on the original path.
    #[tokio::test]
    #[serial(cwd)]
    async fn preview_invocations_are_read_only() {
        use crate::internal::operation::MutationClass;

        let cases: &[(&[&str], CommandScope)] = &[
            (&["libra", "add", "-n", "f"], CommandScope::Worktree),
            (&["libra", "add", "--dry-run", "-u"], CommandScope::Worktree),
            (&["libra", "rm", "--dry-run", "f"], CommandScope::Worktree),
            (&["libra", "clean", "-n"], CommandScope::Worktree),
            (&["libra", "mv", "-n", "f", "g"], CommandScope::Worktree),
            (
                &["libra", "read-tree", "-n", "HEAD"],
                CommandScope::ReadOnly,
            ),
            (&["libra", "prune", "--dry-run"], CommandScope::ReadOnly),
            (
                &["libra", "reflog", "expire", "--dry-run", "--all"],
                CommandScope::Repository,
            ),
            (
                &["libra", "alternates", "prune", "--dry-run"],
                CommandScope::Repository,
            ),
            (
                &["libra", "branch", "--delete-merged", "main", "--dry-run"],
                CommandScope::Repository,
            ),
            (
                &["libra", "cache", "evict", "--dry-run"],
                CommandScope::Repository,
            ),
            (&["libra", "commit", "--dry-run"], CommandScope::Composite),
            (&["libra", "commit", "--porcelain"], CommandScope::Composite),
            (
                &["libra", "merge", "--dry-run", "main"],
                CommandScope::Composite,
            ),
            (
                &["libra", "notes", "prune", "--dry-run"],
                CommandScope::Repository,
            ),
            (
                &["libra", "remote", "prune", "--dry-run", "origin"],
                CommandScope::Repository,
            ),
        ];

        for (argv, expected_scope) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {:?}: {e}", argv);
            });
            assert_eq!(
                command_scope(&cli.command),
                *expected_scope,
                "scope for {argv:?}"
            );
            let got = operation_class_for_command(&cli.command, cli.quiet || cli.machine).await;
            assert_eq!(got, MutationClass::ReadOnly, "operation class for {argv:?}");
        }

        // Non-preview forms stay on the mutation boundary.
        let non_previews: &[&[&str]] = &[
            &["libra", "add", "-u"],
            &["libra", "rm", "f"],
            &["libra", "clean", "-f"],
            &["libra", "mv", "f", "g"],
            &["libra", "reflog", "expire", "--all"],
            &["libra", "alternates", "prune"],
            &["libra", "cache", "evict"],
            &["libra", "prune"],
            &["libra", "commit", "-m", "msg"],
            &["libra", "merge", "main"],
            &["libra", "notes", "prune"],
            &["libra", "remote", "prune", "origin"],
        ];
        for argv in non_previews {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse non-preview {argv:?}: {e}");
            });
            assert_ne!(
                operation_class_for_command(&cli.command, cli.quiet || cli.machine).await,
                MutationClass::ReadOnly,
                "non-preview must stay mutating: {argv:?}"
            );
        }
    }

    #[tokio::test]
    async fn merge_tree_output_only_modes_are_read_only() {
        use crate::internal::operation::MutationClass;

        let cases = [
            (
                &[
                    "libra",
                    "merge-tree",
                    "--write-tree",
                    "--quiet",
                    "ours",
                    "theirs",
                ][..],
                MutationClass::ReadOnly,
            ),
            (
                &[
                    "libra",
                    "--quiet",
                    "merge-tree",
                    "--write-tree",
                    "ours",
                    "theirs",
                ][..],
                MutationClass::ReadOnly,
            ),
            (
                &[
                    "libra",
                    "--machine",
                    "merge-tree",
                    "--write-tree",
                    "ours",
                    "theirs",
                ][..],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "merge-tree", "--write-tree", "ours", "theirs"][..],
                MutationClass::RepoMutation,
            ),
            (
                &[
                    "libra",
                    "merge-tree",
                    "--trivial-merge",
                    "base",
                    "ours",
                    "theirs",
                ][..],
                MutationClass::ReadOnly,
            ),
        ];
        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(argv).expect("parse merge-tree invocation");
            assert_eq!(
                operation_class_for_command(&cli.command, cli.quiet || cli.machine).await,
                expected,
                "operation class for {argv:?}"
            );
        }
    }

    /// G54: parsed tag/remote/reflog/notes forms. Read-only rows are the G1–G13,
    /// G17–G21, and G31–G41 queries; mutation rows are G15–G16, G23–G30, and
    /// G36–G37, G43–G49. Output-equivalence gates (G14/G22/G35/G42) are the
    /// same invocations.
    #[tokio::test]
    #[serial(cwd)]
    async fn operation_class_for_command_repository_matrix() {
        use crate::{internal::operation::MutationClass, utils::test};

        let repo = tempfile::tempdir().expect("temp repo");
        let _guard = test::ChangeDirGuard::new(repo.path());

        let cases: &[(&[&str], MutationClass)] = &[
            (&["libra", "tag"], MutationClass::ReadOnly),
            (&["libra", "tag", "-l"], MutationClass::ReadOnly),
            (&["libra", "tag", "-n", "1"], MutationClass::ReadOnly),
            (
                &["libra", "tag", "--contains", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--no-contains", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--points-at", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--merged", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--no-merged", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--sort=creatordate"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--column=always"],
                MutationClass::ReadOnly,
            ),
            (&["libra", "tag", "--no-column"], MutationClass::ReadOnly),
            (
                &["libra", "tag", "-l", "--no-column", "v1.*"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "tag", "--no-column", "v1.0"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "tag", "-d"], MutationClass::ReadOnly),
            (
                &["libra", "tag", "--verify", "v1.0"],
                MutationClass::ReadOnly,
            ),
            (&["libra", "tag", "v1.0"], MutationClass::RepoMutation),
            (&["libra", "tag", "-d", "v1.0"], MutationClass::RepoMutation),
            (&["libra", "remote", "-v"], MutationClass::ReadOnly),
            (
                &["libra", "remote", "get-url", "origin"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "remote", "show", "--no-query", "origin"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "remote", "prune", "--dry-run", "origin"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "remote", "show", "origin"],
                MutationClass::ReadOnly,
            ),
            (
                &[
                    "libra",
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/repo.git",
                ],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "remote", "remove", "origin"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "remote", "rename", "origin", "upstream"],
                MutationClass::RepoMutation,
            ),
            (
                &[
                    "libra",
                    "remote",
                    "set-url",
                    "origin",
                    "https://example.invalid/other.git",
                ],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "remote", "prune", "origin"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "remote", "set-head", "origin", "main"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "remote", "set-branches", "origin", "main"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "remote", "update"], MutationClass::RepoMutation),
            (&["libra", "reflog"], MutationClass::ReadOnly),
            (
                &["libra", "reflog", "show", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "reflog", "exists", "HEAD"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "reflog", "expire", "--dry-run"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "reflog", "delete", "HEAD@{1}"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "reflog", "expire", "--all"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "notes", "list"], MutationClass::ReadOnly),
            (&["libra", "notes", "show", "HEAD"], MutationClass::ReadOnly),
            (&["libra", "notes", "get-ref"], MutationClass::ReadOnly),
            (
                &["libra", "notes", "prune", "--dry-run"],
                MutationClass::ReadOnly,
            ),
            (
                &["libra", "notes", "add", "-m", "note"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "notes", "append", "-m", "note"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "notes", "edit", "-m", "note"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "notes", "copy", "abc", "def"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "notes", "remove", "HEAD"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "notes", "merge", "refs/notes/other"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "notes", "prune"], MutationClass::RepoMutation),
            // Bare `notes` is the list default in `execute_safe`.
            (&["libra", "notes"], MutationClass::ReadOnly),
            (&["libra", "cloud", "status"], MutationClass::ReadOnly),
            (&["libra", "cloud", "sync"], MutationClass::ReadOnly),
            (
                &["libra", "cloud", "sync", "--force"],
                MutationClass::ReadOnly,
            ),
        ];

        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            let got = operation_class_for_command(&cli.command, cli.quiet || cli.machine).await;
            assert_eq!(got, *expected, "operation class for {argv:?}");
        }

        let restore_cli = Cli::try_parse_from(["libra", "cloud", "restore", "--name", "demo"])
            .expect("parse cloud restore");
        assert!(
            command_has_existing_operation_boundary(&restore_cli.command),
            "cloud restore must bypass the central operation boundary"
        );
    }

    #[tokio::test]
    async fn operation_boundary_for_submodule_subcommands() {
        use crate::internal::operation::MutationClass;

        let cases: &[(&[&str], MutationClass)] = &[
            (&["libra", "submodule"], MutationClass::ReadOnly),
            (&["libra", "submodule", "status"], MutationClass::ReadOnly),
            (&["libra", "submodule", "summary"], MutationClass::ReadOnly),
            (
                &[
                    "libra",
                    "submodule",
                    "add",
                    "https://example.com/sub.git",
                    "sub",
                ],
                MutationClass::RepoMutation,
            ),
            (&["libra", "submodule", "init"], MutationClass::RepoMutation),
            (
                &["libra", "submodule", "update", "--init"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "submodule", "deinit", "sub"],
                MutationClass::RepoMutation,
            ),
            (&["libra", "submodule", "sync"], MutationClass::RepoMutation),
            (
                &[
                    "libra",
                    "submodule",
                    "set-url",
                    "sub",
                    "https://example.com/new.git",
                ],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "submodule", "set-branch", "-b", "main", "sub"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "submodule", "absorbgitdirs"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "submodule", "foreach", "echo ok"],
                MutationClass::ExternalOrUnknown,
            ),
        ];

        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            assert_eq!(
                operation_class_for_command(&cli.command, cli.quiet || cli.machine).await,
                *expected,
                "operation class for {argv:?}"
            );
            assert!(
                !command_has_existing_operation_boundary(&cli.command),
                "{argv:?} must use the central operation boundary"
            );
        }
    }

    #[tokio::test]
    async fn operation_class_for_command_lfs_matrix() {
        use crate::internal::operation::MutationClass;

        let cases: &[(&[&str], MutationClass)] = &[
            (&["libra", "lfs", "locks"], MutationClass::ReadOnly),
            (&["libra", "lfs", "ls-files"], MutationClass::ReadOnly),
            (&["libra", "lfs", "track"], MutationClass::ReadOnly),
            (
                &["libra", "lfs", "track", "*.bin"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "lfs", "untrack", "*.bin"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "lfs", "lock", "a.bin"],
                MutationClass::RepoMutation,
            ),
            (
                &["libra", "lfs", "unlock", "a.bin"],
                MutationClass::RepoMutation,
            ),
        ];

        for (argv, expected) in cases {
            let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            assert_eq!(
                operation_class_for_command(&cli.command, cli.quiet || cli.machine).await,
                *expected,
                "operation class for {argv:?}"
            );
            assert!(
                !command_has_existing_operation_boundary(&cli.command),
                "{argv:?} must use the central operation boundary"
            );
        }
    }

    /// WT-08 (ADR-WT-06): an omitted `stash` subcommand is rewritten to
    /// `stash push`; known subcommands and other commands are untouched.
    #[test]
    fn bare_stash_rewrites_to_push() {
        fn argv(parts: &[&str]) -> Vec<std::ffi::OsString> {
            parts.iter().map(std::ffi::OsString::from).collect()
        }
        fn view(parts: &[&str]) -> Vec<String> {
            rewrite_bare_stash_args(argv(parts))
                .expect("rewrite")
                .iter()
                .map(|token| token.to_string_lossy().into_owned())
                .collect()
        }

        assert_eq!(view(&["libra", "stash"]), ["libra", "stash", "push"]);
        assert_eq!(
            view(&["libra", "stash", "-m", "x"]),
            ["libra", "stash", "push", "-m", "x"]
        );
        assert_eq!(
            view(&["libra", "--json", "stash", "--", "a.txt"]),
            ["libra", "--json", "stash", "push", "--", "a.txt"]
        );
        // Known subcommands, and other commands, are untouched.
        assert_eq!(view(&["libra", "stash", "pop"]), ["libra", "stash", "pop"]);
        assert_eq!(
            view(&["libra", "stash", "list", "--json"]),
            ["libra", "stash", "list", "--json"]
        );
        assert_eq!(view(&["libra", "status"]), ["libra", "status"]);
        // `--help`/`-h` keep the top-level stash help (EXAMPLES banner).
        assert_eq!(
            view(&["libra", "stash", "--help"]),
            ["libra", "stash", "--help"]
        );
        assert_eq!(view(&["libra", "stash", "-h"]), ["libra", "stash", "-h"]);
        // M-BARE B6: an unexpected first token is a usage error with Git's
        // wording (git 2.55.0 exits 128; Libra keeps its usage code).
        let error = rewrite_bare_stash_args(argv(&["libra", "stash", "foo"]))
            .expect_err("unexpected token foo");
        assert_eq!(
            error.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidArguments
        );
        assert!(
            error
                .to_string()
                .contains("'push' can't be assumed due to unexpected token 'foo'"),
            "{error}"
        );
    }

    /// M-WAIT W5: with the generation lock busy, the read-only preflight
    /// skips the bounded replay silently — no warning, no error.
    #[tokio::test]
    #[serial(env)]
    async fn preflight_replay_skips_busy_generation_lock_without_warning() {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let storage = tempfile::tempdir().expect("create storage dir");
            let db_path = storage.path().join(crate::utils::util::DATABASE);
            let db_conn = db::create_database(
                db_path
                    .to_str()
                    .expect("temporary database path should be UTF-8"),
            )
            .await
            .expect("create database");
            ConfigKv::set_with_conn(&db_conn, "libra.repoid", "cli-skip-repo", false)
                .await
                .expect("set repo id");

            // Hold the generation lock with a raw flock; the preflight must skip
            // without waiting and without warning.
            let lock_dir = storage.path().join("object-index-repair-locks");
            std::fs::create_dir_all(&lock_dir).expect("create lock dir");
            let lock_path = lock_dir.join("object-index-repair-generation.lock");
            let lock_file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
                .expect("open generation lock file");
            // SAFETY: flock on an owned descriptor held until the end of the test.
            assert_eq!(
                unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );

            let warnings_before = crate::utils::output::pending_warning_messages().len();
            repair_pending_object_index_updates_before_command(storage.path(), false)
                .await
                .expect("busy preflight must succeed");
            assert_eq!(
                crate::utils::output::pending_warning_messages().len(),
                warnings_before,
                "a busy-lock skip must not emit a replay warning"
            );
        }
        #[cfg(not(unix))]
        {
            // The raw-flock reproduction is unix-only; the skip semantics are
            // covered cross-platform by `client_storage::tests::nonblocking_preflight_skips_busy_generation_lock`.
        }
    }

    /// §C.9: what the CLI actually maps, asserted by CALLING the mapper.
    ///
    /// The declaration-side test in `internal::sequencer` compares a hand-written
    /// list against `SequencerControl::ALL` — which cannot see a change to
    /// `sequencer_control_for` itself. This one parses each real argv and calls
    /// the real function, so removing an arm, or reintroducing one that should
    /// not exist, fails here.
    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn sequencer_control_mapping_matches_the_cli_grammar() {
        use crate::internal::sequencer::{SequenceKind, SequencerControl};

        let cases: &[(&[&str], Option<SequencerControl>)] = &[
            // A dry run promises no writes, and the boundary PERSISTS a row.
            (&["libra", "merge", "--dry-run", "topic"], None),
            (
                &["libra", "merge", "topic"],
                Some(SequencerControl::Start(SequenceKind::Merge)),
            ),
            (
                &["libra", "merge", "--continue"],
                Some(SequencerControl::Continue(SequenceKind::Merge)),
            ),
            (
                &["libra", "merge", "--restart"],
                Some(SequencerControl::Restart(SequenceKind::Merge)),
            ),
            (
                &["libra", "merge", "--abort"],
                Some(SequencerControl::Abort(SequenceKind::Merge)),
            ),
            (
                &["libra", "revert", "--skip"],
                Some(SequencerControl::Skip(SequenceKind::Revert)),
            ),
            (
                &["libra", "cherry-pick", "--quit"],
                Some(SequencerControl::Quit(SequenceKind::CherryPick)),
            ),
            (
                &["libra", "rebase", "--continue"],
                Some(SequencerControl::Continue(SequenceKind::Rebase)),
            ),
            (&["libra", "am", "--abort"], Some(SequencerControl::AmAbort)),
            (
                &["libra", "am", "--retry"],
                Some(SequencerControl::AmContinue),
            ),
            (
                &["libra", "bisect", "reset"],
                Some(SequencerControl::BisectReset),
            ),
            (
                &["libra", "bisect", "run", "true"],
                Some(SequencerControl::BisectRun),
            ),
            // Not a sequencer control at all.
            (&["libra", "status"], None),
            (&["libra", "log"], None),
        ];

        for (argv, expected) in cases {
            let parsed = Cli::try_parse_from(argv.iter().map(std::ffi::OsString::from))
                .unwrap_or_else(|error| panic!("{argv:?} must parse: {error}"));
            let actual = sequencer_control_for(&parsed.command).await;
            assert_eq!(
                actual, *expected,
                "{argv:?} maps to {actual:?}, expected {expected:?}"
            );
        }
    }

    #[test]
    #[serial(cwd, env, warning_tracker)]
    fn background_index_failures_warn_unless_command_owns_stricter_barrier() {
        use command::cloud::CloudBackupConfiguration;

        for state in [
            CloudBackupConfiguration::Configured,
            CloudBackupConfiguration::PartiallyConfigured,
            CloudBackupConfiguration::Unknown,
        ] {
            output::reset_warning_tracker();
            report_background_index_update_outcome(4, 6, false, state);
            assert!(
                output::warning_was_emitted(),
                "{state:?} should emit post-envelope warning on new failures"
            );

            output::reset_warning_tracker();
            report_background_index_update_outcome(4, 6, true, state);
            assert!(!output::warning_was_emitted());
            report_background_index_update_outcome(6, 6, false, state);
            assert!(!output::warning_was_emitted());
        }

        output::reset_warning_tracker();
        report_background_index_update_outcome(
            4,
            6,
            false,
            CloudBackupConfiguration::NotConfigured,
        );
        assert!(
            !output::warning_was_emitted(),
            "NotConfigured must not emit a post-envelope warning"
        );
    }

    #[test]
    #[serial(cwd, env, warning_tracker)]
    fn background_index_post_envelope_level_matrix() {
        use command::cloud::CloudBackupConfiguration;

        let cases = [
            (CloudBackupConfiguration::NotConfigured, false),
            (CloudBackupConfiguration::Configured, true),
            (CloudBackupConfiguration::PartiallyConfigured, true),
            (CloudBackupConfiguration::Unknown, true),
        ];
        for (state, expect_warning) in cases {
            // Timeout only
            output::reset_warning_tracker();
            emit_background_index_drain_diagnostics(state, false, 0, false);
            assert_eq!(
                output::warning_was_emitted(),
                expect_warning,
                "timeout-only warning expectation failed for {state:?}"
            );

            // Failures only
            output::reset_warning_tracker();
            emit_background_index_drain_diagnostics(state, true, 3, false);
            assert_eq!(
                output::warning_was_emitted(),
                expect_warning,
                "failures-only warning expectation failed for {state:?}"
            );

            // Combined timeout + failures
            output::reset_warning_tracker();
            emit_background_index_drain_diagnostics(state, false, 2, false);
            assert_eq!(
                output::warning_was_emitted(),
                expect_warning,
                "combined warning expectation failed for {state:?}"
            );
        }
    }

    fn capture_object_index_drain_warn_events<F: FnOnce()>(
        f: F,
    ) -> Vec<(tracing::Level, Vec<(String, String)>)> {
        use std::sync::{Arc, Mutex};

        use tracing::{Event, Level, Metadata, Subscriber, field::Visit, span};

        #[derive(Default)]
        struct FieldRecorder {
            fields: Vec<(String, String)>,
        }

        impl Visit for FieldRecorder {
            fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                self.fields
                    .push((field.name().to_string(), value.to_string()));
            }

            fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
                self.fields
                    .push((field.name().to_string(), value.to_string()));
            }

            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.fields
                    .push((field.name().to_string(), format!("{value:?}")));
            }
        }

        type CapturedWarnEvent = (Level, Vec<(String, String)>);

        struct WarnCapture {
            events: Arc<Mutex<Vec<CapturedWarnEvent>>>,
        }

        impl Subscriber for WarnCapture {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool {
                metadata.target() == "libra::object_index_drain"
            }
            fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
                span::Id::from_u64(1)
            }
            fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
            fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
            fn event(&self, event: &Event<'_>) {
                let mut recorder = FieldRecorder::default();
                event.record(&mut recorder);
                self.events
                    .lock()
                    .expect("lock warn capture")
                    .push((*event.metadata().level(), recorder.fields));
            }
            fn enter(&self, _: &span::Id) {}
            fn exit(&self, _: &span::Id) {}
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = WarnCapture {
            events: Arc::clone(&events),
        };
        tracing::subscriber::with_default(subscriber, f);
        events.lock().expect("lock captured").clone()
    }

    #[test]
    #[serial(cwd, env, warning_tracker)]
    fn background_index_quiet_diagnostic_names_counts() {
        use command::cloud::CloudBackupConfiguration;
        use tracing::Level;

        output::reset_warning_tracker();
        let captured = capture_object_index_drain_warn_events(|| {
            emit_background_index_drain_diagnostics(
                CloudBackupConfiguration::NotConfigured,
                false,
                3,
                false,
            );
        });
        assert!(
            !output::warning_was_emitted(),
            "NotConfigured must not trigger post-envelope warning tracker"
        );
        assert_eq!(
            captured.len(),
            1,
            "NotConfigured must emit exactly one tracing::warn! event"
        );
        assert_eq!(captured[0].0, Level::WARN);
        assert!(
            captured[0]
                .1
                .iter()
                .any(|(k, v)| k == "failed_objects" && v == "3"),
            "warn event must record failed_objects=3: {:?}",
            captured[0].1
        );
        assert!(
            captured[0]
                .1
                .iter()
                .any(|(k, v)| k == "timed_out" && v == "true"),
            "warn event must record timed_out=true: {:?}",
            captured[0].1
        );
    }

    #[test]
    #[serial(cwd, env, warning_tracker)]
    fn failed_command_drain_suppresses_stderr_warning_and_logs_tracing() {
        use tracing::Level;

        output::reset_warning_tracker();
        let captured = capture_object_index_drain_warn_events(|| {
            emit_failed_command_background_index_drain_diagnostics(false, 2, 8, false);
        });
        assert!(
            !output::warning_was_emitted(),
            "failed command drain must never emit post-envelope stderr warnings"
        );
        assert_eq!(
            captured.len(),
            1,
            "failed command drain with new failures/timeout must emit one tracing::warn! event"
        );
        assert_eq!(captured[0].0, Level::WARN);
        assert!(
            captured[0]
                .1
                .iter()
                .any(|(k, v)| k == "failed_objects" && v == "6"),
            "warn event must record failed_objects=6: {:?}",
            captured[0].1
        );
        assert!(
            captured[0]
                .1
                .iter()
                .any(|(k, v)| k == "timed_out" && v == "true"),
            "warn event must record timed_out=true: {:?}",
            captured[0].1
        );

        output::reset_warning_tracker();
        let clean = capture_object_index_drain_warn_events(|| {
            emit_failed_command_background_index_drain_diagnostics(true, 4, 4, false);
            emit_failed_command_background_index_drain_diagnostics(false, 4, 5, true);
        });
        assert!(!output::warning_was_emitted());
        assert!(
            clean.is_empty(),
            "drained zero-failure or self-handled command must emit no warn event: {clean:?}"
        );
    }

    #[test]
    fn drain_warning_plan_timeout_suppressed_when_not_configured() {
        use command::cloud::CloudBackupConfiguration;

        let plan = drain_warning_plan(CloudBackupConfiguration::NotConfigured, false, 0, false);
        assert_eq!(
            plan,
            DrainWarningPlan {
                timeout: None,
                failures: None,
            }
        );
    }

    #[test]
    fn repair_pending_partial_warning_is_cloud_neutral_with_shared_next_step() {
        let msg = format_repair_pending_warning(RepairPendingWarning::Partial { repaired: 5 });
        assert_eq!(
            msg,
            format!(
                "replayed 5 durable object-index repair marker(s), but more remain; {OBJECT_INDEX_REPAIR_NEXT_STEP}"
            )
        );
        assert!(
            !msg.to_ascii_lowercase().contains("cloud"),
            "partial replay warning must not mention cloud: {msg}"
        );
        assert!(msg.contains(OBJECT_INDEX_REPAIR_NEXT_STEP));
    }

    #[test]
    fn repair_pending_failure_warning_is_cloud_neutral_with_shared_next_step() {
        let msg = format_repair_pending_warning(RepairPendingWarning::Failed {
            error: "corrupt marker",
        });
        assert_eq!(
            msg,
            format!(
                "durable object-index repair is still pending: corrupt marker; {OBJECT_INDEX_REPAIR_NEXT_STEP}"
            )
        );
        assert!(
            !msg.to_ascii_lowercase().contains("cloud"),
            "failure replay warning must not mention cloud: {msg}"
        );
        assert!(msg.contains(OBJECT_INDEX_REPAIR_NEXT_STEP));
    }

    mod object_index_repair {
        use super::*;

        /// GII-15 AC4 / GIC-12 AC3: with 10 replayable markers (> page cap 3),
        /// non-cloud preflight replays one bounded page silently (zero stderr
        /// warnings), while `Commands::Cloud` (`require_complete == true`) still
        /// fails closed with `LBR-IO-002`.
        #[tokio::test]
        async fn pending_backlog_keeps_cloud_fail_closed() {
            let cli = Cli::try_parse_from(["libra", "cloud", "sync"]).expect("parse cloud sync");
            assert!(
                command_requires_complete_object_index(&cli.command),
                "Commands::Cloud must require complete object-index repair"
            );

            let storage = tempfile::tempdir().expect("create storage dir");
            let db_path = storage.path().join(crate::utils::util::DATABASE);
            #[cfg(feature = "storage-sqlite")]
            {
                let db_conn = db::create_database(
                    db_path
                        .to_str()
                        .expect("temporary database path should be UTF-8"),
                )
                .await
                .expect("create sqlite database");
                ConfigKv::set_with_conn(&db_conn, "libra.repoid", "cli-backlog-repo", false)
                    .await
                    .expect("set repo id");
                ConfigKv::set_with_conn(&db_conn, "core.objectformat", "sha1", false)
                    .await
                    .expect("set objectformat");
                db_conn.close().await.expect("close sqlite database");
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                crate::storage::runtime::init_redb_repository_storage(storage.path())
                    .await
                    .expect("init redb repository storage");
                let store =
                    crate::storage::runtime::open_repo_config_store_read_write(storage.path())
                        .await
                        .expect("open redb repo config store");
                ConfigKv::set_with_store(store.as_ref(), "libra.repoid", "cli-backlog-repo", false)
                    .await
                    .expect("set repo id");
                ConfigKv::set_with_store(store.as_ref(), "core.objectformat", "sha1", false)
                    .await
                    .expect("set objectformat");
                drop(store);
            }

            let marker_dir = storage.path().join("object-index-repair");
            std::fs::create_dir_all(&marker_dir).expect("create marker dir");
            for idx in 1u32..=10 {
                let oid = format!("{idx:040x}");
                let marker = serde_json::json!({
                    "schema_version": 1,
                    "o_id": oid,
                    "o_type": "blob",
                    "o_size": 4,
                });
                let path = marker_dir.join(format!("{oid}.blob.json"));
                std::fs::write(
                    &path,
                    serde_json::to_vec(&marker).expect("serialize marker"),
                )
                .expect("write marker");
            }

            let _cap =
                crate::utils::client_storage::install_test_object_index_page_cap(&db_path, 3);

            // Non-cloud command preflight (`require_complete = false`): replays 3 markers
            // and succeeds without recording any stderr warning.
            let warnings_before = crate::utils::output::pending_warning_messages().len();
            repair_pending_object_index_updates_before_command(storage.path(), false)
                .await
                .expect("non-cloud bounded preflight must succeed");
            assert_eq!(
                crate::utils::output::pending_warning_messages().len(),
                warnings_before,
                "non-cloud preflight partial replay must not emit warnings"
            );

            // Cloud command preflight (`require_complete = true`): 7 markers remain (> cap 3),
            // so preflight must fail closed with LBR-IO-002.
            let err = repair_pending_object_index_updates_before_command(storage.path(), true)
                .await
                .expect_err("cloud preflight must fail closed when backlog exceeds one page");
            assert_eq!(
                err.stable_code(),
                crate::utils::error::StableErrorCode::IoWriteFailed,
                "expected LBR-IO-002, got: {err}"
            );
            assert!(
                err.message().contains(
                    "cannot run this operation while durable local object-index repair is pending"
                ),
                "unexpected cloud preflight error message: {}",
                err.message()
            );
        }
    }

    #[test]
    fn drain_warning_plan_timeout_kept_when_cloud_configured() {
        use command::cloud::CloudBackupConfiguration;

        for state in [
            CloudBackupConfiguration::Configured,
            CloudBackupConfiguration::PartiallyConfigured,
            CloudBackupConfiguration::Unknown,
        ] {
            let plan = drain_warning_plan(state, false, 0, false);
            assert_eq!(
                plan,
                DrainWarningPlan {
                    timeout: Some(BACKGROUND_INDEX_DRAIN_BUDGET_SECS),
                    failures: None,
                },
                "timeout must be kept for {state:?}"
            );
        }
    }

    #[test]
    fn drain_warning_plan_combined_kept_when_cloud_configured() {
        use command::cloud::CloudBackupConfiguration;

        let plan = drain_warning_plan(CloudBackupConfiguration::Configured, false, 2, false);
        assert_eq!(
            plan,
            DrainWarningPlan {
                timeout: Some(BACKGROUND_INDEX_DRAIN_BUDGET_SECS),
                failures: Some(2),
            }
        );
    }

    #[test]
    fn drain_warning_plan_combined_suppressed_when_not_configured() {
        use command::cloud::CloudBackupConfiguration;

        let plan = drain_warning_plan(CloudBackupConfiguration::NotConfigured, false, 2, false);
        assert_eq!(
            plan,
            DrainWarningPlan {
                timeout: None,
                failures: None,
            }
        );
    }

    #[tokio::test]
    async fn background_index_probe_skipped_when_fully_drained() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        use command::cloud::CloudBackupConfiguration;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        finish_background_index_drain_with_probe(true, 4, 4, false, || {
            let calls_ref = Arc::clone(&calls_ref);
            async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                CloudBackupConfiguration::NotConfigured
            }
        })
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "fully drained with zero new failures must skip cloud config probe"
        );

        let calls_ref2 = Arc::clone(&calls);
        finish_background_index_drain_with_probe(false, 4, 5, true, || {
            let calls_ref2 = Arc::clone(&calls_ref2);
            async move {
                calls_ref2.fetch_add(1, Ordering::SeqCst);
                CloudBackupConfiguration::NotConfigured
            }
        })
        .await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "commands owning a stricter barrier must also skip the probe"
        );
    }

    #[test]
    fn destructive_agent_clean_requires_a_complete_object_index() {
        let destructive = Cli::try_parse_from(["libra", "agent", "clean", "--gc"])
            .expect("valid destructive agent clean arguments");
        assert!(command_requires_complete_object_index(&destructive.command));

        let preview = Cli::try_parse_from(["libra", "agent", "clean", "--gc", "--dry-run"])
            .expect("valid agent clean preview arguments");
        assert!(
            !command_requires_complete_object_index(&preview.command),
            "a no-write preview need not wait for catalog repair"
        );
    }

    #[test]
    fn cherry_pick_short_gpg_sign_survives_root_cli_parsing() {
        let cli = Cli::try_parse_from(["libra", "cherry-pick", "-S", "deadbeef"])
            .expect("valid cherry-pick arguments should parse");
        let Commands::CherryPick(args) = cli.command else {
            panic!("expected cherry-pick command");
        };
        assert!(args.gpg_sign);
        assert!(!args.no_gpg_sign);
    }
    use crate::utils::{output, test};

    fn apply_runtime_flags_for_test(argv: &[&str]) -> CliResult<()> {
        prepare_cli_invocation_state();
        let cli = Cli::try_parse_from(argv).unwrap();
        apply_global_runtime_flags(&cli)
    }

    /// Scenario: running `libra` with no arguments should show usage information without
    /// an `error:` prefix, matching the behaviour of `git` and other standard tools.
    /// The underlying `arg_required_else_help = true` flag triggers clap's
    /// `DisplayHelpOnMissingArgumentOrSubcommand` path, which we treat the same as
    /// `DisplayHelp` — i.e. print and return `Ok(())`.
    #[test]
    fn no_subcommand_shows_help_without_error_prefix() {
        let err = Cli::try_parse_from(["libra"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    /// Scenario: clap's `debug_assert` walks the entire command tree and panics on any
    /// structural mistake (duplicate flags, conflicting aliases, malformed value
    /// parsers). This test is the cheapest way to keep the giant `Commands` enum
    /// honest as new subcommands are added.
    /// See: <https://docs.rs/clap/latest/clap/_derive/_tutorial/chapter_4/index.html>
    #[test]
    fn verify_cli() {
        use clap::CommandFactory;

        Cli::command().debug_assert()
    }

    /// Scenario: `libra import` is intentionally not a subcommand because importing
    /// is exposed via `libra config --import`. This test guards the redirect hint
    /// emitted by [`parse_error_hints`] / [`REDIRECTED_COMMANDS`] so users typing the
    /// natural-but-wrong word are pointed at the real flag.
    #[tokio::test]
    async fn parse_error_shows_import_hint() {
        let argv: Vec<std::ffi::OsString> = vec!["libra".into(), "import".into()];
        let clap_err = Cli::try_parse_from(argv.clone()).unwrap_err();
        let err = classify_parse_error(&argv, &clap_err);
        let msg = err.render();
        assert!(
            msg.contains("You probably want `libra config --import`."),
            "got: {msg}"
        );
    }

    #[test]
    fn removed_code_provider_points_to_agent_capture() {
        for provider_arg in [
            vec!["code", "--provider", "claudecode"],
            vec!["code", "--provider=claudecode"],
        ] {
            let argv: Vec<std::ffi::OsString> = std::iter::once("libra")
                .chain(provider_arg)
                .map(Into::into)
                .collect();
            let clap_err = Cli::try_parse_from(argv.clone()).unwrap_err();
            let msg = classify_parse_error(&argv, &clap_err).render();
            assert!(msg.contains("`libra code` was removed"), "got: {msg}");
            assert!(msg.contains("`libra agent`"), "got: {msg}");
            assert!(!msg.contains("--provider codex"), "got: {msg}");
            assert!(!msg.contains("--provider anthropic"), "got: {msg}");
            assert!(!msg.contains("--resume <thread_id>"), "got: {msg}");
        }
    }

    /// Scenario: the `branch` command advertises a `br` alias for ergonomics. This
    /// test ensures the alias keeps resolving even after the `Commands` enum is
    /// reordered or extended.
    #[test]
    fn clap_alias_br_resolves_to_branch() {
        let cli = Cli::try_parse_from(["libra", "br"]).unwrap();
        assert!(
            matches!(cli.command, Commands::Branch(_)),
            "`br` should parse as the branch subcommand"
        );
    }

    /// Scenario: the `config` command advertises a `cfg` alias. Mirrors
    /// [`clap_alias_br_resolves_to_branch`] for the second alias that tends to break
    /// when the subcommand list is touched.
    #[test]
    fn clap_alias_cfg_resolves_to_config() {
        let cli = Cli::try_parse_from(["libra", "cfg"]).unwrap();
        assert!(
            matches!(cli.command, Commands::Config(_)),
            "`cfg` should parse as the config subcommand"
        );
    }

    #[test]
    fn index_pack_progress_rewrite_keeps_pack_positional() {
        let rewritten = rewrite_index_pack_progress_args(vec![
            "libra".into(),
            "index-pack".into(),
            "--progress".into(),
            "fixture.pack".into(),
        ]);

        assert_eq!(
            rewritten,
            vec!["libra", "index-pack", "--progress=text", "fixture.pack"]
        );
    }

    #[test]
    fn index_pack_no_progress_rewrite_uses_global_none_mode() {
        let rewritten = rewrite_index_pack_progress_args(vec![
            "libra".into(),
            "--progress".into(),
            "none".into(),
            "index-pack".into(),
            "--no-progress".into(),
            "fixture.pack".into(),
        ]);

        assert_eq!(
            rewritten,
            vec![
                "libra",
                "--progress",
                "none",
                "index-pack",
                "--progress=none",
                "fixture.pack"
            ]
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__forced() {
        let rewritten =
            rewrite_push_progress_args(os_argv(&["libra", "push", "--progress", "origin", "main"]));
        assert_eq!(
            rewritten,
            os_argv(&["libra", "push", "--force-progress", "origin", "main"])
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__mode_word_kept() {
        let input = os_argv(&["libra", "push", "--progress", "text", "origin"]);
        assert_eq!(rewrite_push_progress_args(input.clone()), input);
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__after_double_dash() {
        let input = os_argv(&["libra", "push", "--", "--progress"]);
        assert_eq!(rewrite_push_progress_args(input.clone()), input);
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__other_subcommand() {
        let input = os_argv(&["libra", "fetch", "--progress", "origin"]);
        assert_eq!(rewrite_push_progress_args(input.clone()), input);
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__after_valued_global() {
        let rewritten = rewrite_push_progress_args(os_argv(&[
            "libra",
            "--max-connections",
            "1",
            "push",
            "--progress",
            "origin",
            "main",
        ]));
        assert_eq!(
            rewritten,
            os_argv(&[
                "libra",
                "--max-connections",
                "1",
                "push",
                "--force-progress",
                "origin",
                "main"
            ])
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__after_equals_global() {
        let rewritten = rewrite_push_progress_args(os_argv(&[
            "libra",
            "--max-connections=1",
            "push",
            "--progress",
            "origin",
            "main",
        ]));
        assert_eq!(
            rewritten,
            os_argv(&[
                "libra",
                "--max-connections=1",
                "push",
                "--force-progress",
                "origin",
                "main"
            ])
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__after_bare_color() {
        let rewritten = rewrite_push_progress_args(os_argv(&[
            "libra",
            "--color",
            "push",
            "--progress",
            "origin",
            "main",
        ]));
        assert_eq!(
            rewritten,
            os_argv(&[
                "libra",
                "--color",
                "push",
                "--force-progress",
                "origin",
                "main"
            ])
        );
    }

    #[test]
    #[allow(non_snake_case)]
    fn push_progress_rewrite__after_color_equals() {
        let rewritten = rewrite_push_progress_args(os_argv(&[
            "libra",
            "--color=never",
            "push",
            "--progress",
            "origin",
            "main",
        ]));
        assert_eq!(
            rewritten,
            os_argv(&[
                "libra",
                "--color=never",
                "push",
                "--force-progress",
                "origin",
                "main"
            ])
        );
    }

    #[test]
    fn clone_progress_rewrite_keeps_url_positional() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--progress".into(),
            "file:///tmp/src".into(),
            "dest".into(),
        ]);

        assert_eq!(
            rewritten,
            vec![
                "libra",
                "clone",
                "--progress=text",
                "file:///tmp/src",
                "dest"
            ]
        );
    }

    #[test]
    fn clone_progress_rewrite_preserves_explicit_modes() {
        let explicit_mode = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--progress=json".into(),
            "file:///tmp/src".into(),
        ]);
        assert_eq!(
            explicit_mode,
            vec!["libra", "clone", "--progress=json", "file:///tmp/src"]
        );

        let no_progress = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--no-progress".into(),
            "file:///tmp/src".into(),
        ]);
        assert_eq!(
            no_progress,
            vec!["libra", "clone", "--no-progress", "file:///tmp/src"]
        );

        // A bare `--progress` after another subcommand stays untouched.
        let other_subcommand =
            rewrite_clone_progress_args(vec!["libra".into(), "fetch".into(), "--progress".into()]);
        assert_eq!(other_subcommand, vec!["libra", "fetch", "--progress"]);
    }

    #[test]
    fn clone_progress_rewrite_reserves_legacy_mode_names() {
        // A source named `text` must be separated with `--`; otherwise the
        // legacy `--progress text` spelling consumes it as the mode.
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--progress".into(),
            "--".into(),
            "text".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec!["libra", "clone", "--progress=text", "--", "text", "dest"]
        );
    }

    #[test]
    fn clone_progress_rewrite_stops_at_double_dash() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--".into(),
            "--progress".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec!["libra", "clone", "--", "--progress", "dest"]
        );
    }

    #[test]
    fn clone_progress_rewrite_does_not_touch_other_subcommands() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "fetch".into(),
            "--progress".into(),
            "clone".into(),
        ]);
        assert_eq!(rewritten, vec!["libra", "fetch", "--progress", "clone"]);
    }

    #[test]
    fn clone_progress_rewrite_does_not_touch_tokens_after_double_dash() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "clone".into(),
            "--".into(),
            "--progress".into(),
            "clone".into(),
        ]);
        assert_eq!(
            rewritten,
            vec!["libra", "clone", "--", "--progress", "clone"]
        );
    }

    #[test]
    fn clone_progress_rewrite_handles_value_flag_between_progress_and_clone() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "--progress".into(),
            "--max-connections".into(),
            "2".into(),
            "clone".into(),
            "file:///tmp/src".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec![
                "libra",
                "--progress=text",
                "--max-connections",
                "2",
                "clone",
                "file:///tmp/src",
                "dest"
            ]
        );
    }

    #[test]
    fn clone_progress_rewrite_handles_global_flag_between_progress_and_clone() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "--progress".into(),
            "--quiet".into(),
            "clone".into(),
            "file:///tmp/src".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec![
                "libra",
                "--progress=text",
                "--quiet",
                "clone",
                "file:///tmp/src",
                "dest"
            ]
        );
    }

    #[test]
    fn clone_progress_rewrite_handles_global_flags_before_progress() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "--quiet".into(),
            "--progress".into(),
            "clone".into(),
            "file:///tmp/src".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec![
                "libra",
                "--quiet",
                "--progress=text",
                "clone",
                "file:///tmp/src",
                "dest"
            ]
        );
    }

    #[test]
    fn clone_progress_rewrite_handles_global_prefix() {
        let rewritten = rewrite_clone_progress_args(vec![
            "libra".into(),
            "--progress".into(),
            "clone".into(),
            "file:///tmp/src".into(),
            "dest".into(),
        ]);
        assert_eq!(
            rewritten,
            vec![
                "libra",
                "--progress=text",
                "clone",
                "file:///tmp/src",
                "dest"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn worktree_umount_preflight_does_not_require_repo() {
        let cli = Cli::try_parse_from(["libra", "worktree", "umount", "/tmp/libra-task"]).unwrap();

        let preflight = command_preflight(&cli.command, false).unwrap();
        assert!(preflight.storage.is_none());
        assert!(!preflight.upgrade_schema);
        assert!(!preflight.set_hash_kind);
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial(cwd, env)]
    async fn hash_object_read_only_preflight_skips_schema_guard() {
        let repo = tempfile::tempdir().expect("failed to create test repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = test::ChangeDirGuard::new(repo.path());
        let cli = Cli::try_parse_from(["libra", "hash-object", "hello.txt"]).unwrap();

        let preflight = command_preflight(&cli.command, false).unwrap();
        assert!(preflight.storage.is_some());
        assert!(!preflight.upgrade_schema);
        assert!(preflight.set_hash_kind);
    }

    #[test]
    #[serial(cwd, hash_kind)]
    fn read_tree_dry_run_routes_to_read_only_without_schema_upgrade() {
        let temp = tempfile::tempdir().expect("create tempdir");
        let storage = temp.path().join(".libra");
        std::fs::create_dir_all(storage.join("objects")).expect("create .libra/objects");
        std::fs::write(storage.join("libra.db"), b"").expect("create placeholder libra.db");
        let _guard = test::ChangeDirGuard::new(temp.path());

        let dry_run = Cli::try_parse_from(["libra", "read-tree", "-n", "--reset", "-u", "HEAD"])
            .expect("parse read-tree -n");
        assert_eq!(command_scope(&dry_run.command), CommandScope::ReadOnly);
        let dry_preflight =
            command_preflight(&dry_run.command, false).expect("dry-run preflight succeeds");
        assert!(dry_preflight.storage.is_some());
        assert!(!dry_preflight.upgrade_schema);
        assert!(dry_preflight.set_hash_kind);

        let mutating = Cli::try_parse_from(["libra", "read-tree", "--reset", "-u", "HEAD"])
            .expect("parse read-tree --reset -u");
        assert_eq!(command_scope(&mutating.command), CommandScope::Worktree);
        let mut_preflight =
            command_preflight(&mutating.command, false).expect("mutating preflight succeeds");
        assert!(mut_preflight.storage.is_some());
        assert!(mut_preflight.upgrade_schema);
        assert!(mut_preflight.set_hash_kind);
    }

    #[test]
    fn hook_entry_uses_the_shared_grammar_and_defaults() {
        for provider in ["claude", "codex", "gemini"] {
            for tail in [
                vec!["tool-use", "--capture-budget-ms", "29000"],
                vec!["session-start"],
                vec!["stop", "--machine", "--offline"],
                vec!["--capture-budget-ms=1", "observe"],
                vec!["stop", "--capture-budget-ms", "0"],
                vec!["unknown"],
                vec!["tool-use", "-c", "bad"],
            ] {
                let argv = os_argv(&[vec!["libra", "hooks", provider], tail].concat());
                let full = Cli::try_parse_from(&argv);
                let short = invocation_command(&argv)
                    .try_get_matches_from(&argv)
                    .and_then(|mut m| <Cli as clap::FromArgMatches>::from_arg_matches_mut(&mut m));
                match (full, short) {
                    (Ok(a), Ok(b)) => assert_eq!(format!("{a:?}"), format!("{b:?}")),
                    (Err(a), Err(b)) => assert_eq!(a.kind(), b.kind()),
                    _ => panic!("hook parser mismatch: {argv:?}"),
                }
            }
        }
        for prefix in ["-c", "-C", "--json", "agent", "--"] {
            assert!(
                invocation_command(&os_argv(&["libra", prefix, "hooks"]))
                    .find_subcommand("config")
                    .is_some()
            );
        }
    }

    #[test]
    fn bare_subcommand_shortcut_agrees_with_the_root_grammar() {
        let root = Cli::command();
        let ui = root.find_subcommand("ui").unwrap();
        assert_eq!(ui.get_all_aliases().count(), 0);
        assert!(!matches!(
            Cli::try_parse_from(["libra", "u"]),
            Ok(Cli {
                command: Commands::Ui(_),
                ..
            })
        ));
        for tail in [
            "agent",
            "hooks",
            "__capture-spool-drain",
            "",
            "--",
            "-c",
            "--progress",
            "ui",
        ] {
            let argv = ["libra", tail, "clone", "ui"].map(std::ffi::OsString::from);
            assert_eq!(
                find_subcommand_index(&argv),
                find_subcommand_with_root(&argv, &root)
            );
        }
    }

    /// Scenario: the main-thread window launch must accept `ui` together with
    /// any global flag, on either side of the subcommand. Global flags are
    /// `global = true` in clap, so refusing `libra ui --no-pager` would send it
    /// to the dispatcher, which cannot own the main thread and reports a
    /// misleading `LBR-UNSUPPORTED-001` for a direct executable run. Help,
    /// version, unknown flags and extra positional arguments stay on the clap
    /// path so their usage output and exit codes are unchanged.
    #[test]
    fn ui_window_launch_accepts_ui_with_global_flags() {
        let launch = |args: &[&str]| {
            let argv = args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            ui_window_launch(&argv)
        };
        assert!(launch(&["libra", "ui"]));
        assert!(launch(&["libra", "--no-pager", "ui"]));
        assert!(launch(&["libra", "--json", "ui"]));
        assert!(launch(&["libra", "ui", "--no-pager"]));
        assert!(launch(&["libra", "ui", "--json"]));
        assert!(launch(&["libra", "ui", "--json=compact"]));
        assert!(launch(&["libra", "ui", "--quiet"]));
        assert!(launch(&["libra", "--json=compact", "ui", "--no-color"]));
        assert!(launch(&["libra", "ui", "--max-connections", "4"]));
        assert!(!launch(&["libra", "ui", "--help"]));
        assert!(!launch(&["libra", "ui", "-h"]));
        assert!(!launch(&["libra", "ui", "--bogus"]));
        assert!(!launch(&["libra", "ui", "extra"]));
        assert!(!launch(&["libra", "status"]));
        assert!(!launch(&["libra", "--help"]));
        assert!(!launch(&["libra"]));
    }

    /// Scenario: every visible command in [`Commands`] must appear in the
    /// `Command Groups:` section of `ROOT_AFTER_HELP`. Hidden commands
    /// (e.g. `index-pack`, `hooks`) are intentionally excluded. This
    /// guards against new visible commands being added without an
    /// accompanying group entry, which would make them invisible in
    /// scenario-grouped `libra --help` output even though they remain
    /// callable.
    #[test]
    fn root_after_help_lists_every_visible_command() {
        use clap::CommandFactory;

        // Curated allowlist of hidden commands (mirrors `hide = true`
        // attributes on `Commands::*` variants in this file).
        const HIDDEN_COMMANDS: &[&str] = &[
            "index-pack",
            "hooks",
            "pack-objects",
            "multi-pack-index",
            "receive-pack",
            "upload-pack",
        ];

        let cli = Cli::command();
        for subcommand in cli.get_subcommands() {
            let name = subcommand.get_name();
            if HIDDEN_COMMANDS.contains(&name) || subcommand.is_hide_set() {
                continue;
            }
            // `--help` is registered as an alias; skip it.
            if name == "help" {
                continue;
            }
            assert!(
                ROOT_AFTER_HELP.contains(name),
                "ROOT_AFTER_HELP must list every visible command in some \
                 'Command Groups:' row; missing: `{name}`. Either add it to \
                 the appropriate group in src/cli.rs:ROOT_AFTER_HELP or, if \
                 it should be hidden, mark it `hide = true` and add it to \
                 HIDDEN_COMMANDS in this test."
            );
        }
    }

    /// Scenario: clap's built-in Levenshtein matcher should suggest `init` for the
    /// typo `initt`. We accept either "Hint:" (Libra-formatted) or "similar"
    /// (clap-formatted) so the test survives clap upgrades that re-word the message.
    #[tokio::test]
    async fn clap_fuzzy_suggests_similar_command() {
        // "initt" is close enough to "init" for clap's built-in fuzzy match.
        let argv: Vec<std::ffi::OsString> = vec!["libra".into(), "initt".into()];
        let clap_err = Cli::try_parse_from(argv.clone()).unwrap_err();
        let err = classify_parse_error(&argv, &clap_err);
        let msg = err.render();
        // Clap should include its own "tip: a similar subcommand exists: 'init'".
        assert!(
            msg.contains("Hint:") || msg.contains("similar"),
            "expected clap fuzzy-match suggestion, got: {msg}"
        );
    }

    /// Scenario: the warning tracker is a process-global static. In long-lived
    /// processes (UI adapters, tests) a previously-recorded warning would otherwise leak
    /// into the next invocation and silently flip the exit code under
    /// `--exit-code-on-warning`. This test seeds a stale warning, then verifies that
    /// [`prepare_cli_invocation_state`] clears it before dispatch.
    #[test]
    #[serial(env, warning_tracker)]
    fn parse_async_resets_warning_tracker_before_dispatch() {
        output::record_warning();
        assert!(output::warning_was_emitted());

        prepare_cli_invocation_state();

        assert!(
            !output::warning_was_emitted(),
            "top-level CLI dispatch should clear stale warning state before running"
        );
    }

    /// Scenario: the global `--sync-data` flag (lore.md §0.5) must actually flip
    /// the process-global durability hook, from either flag placement, and a run
    /// without it (env disabled) must leave the hook off. Uses `logfile info`
    /// as a benign, repo-free command that still runs the post-parse flag
    /// override before dispatch.
    #[tokio::test(flavor = "current_thread")]
    #[serial(env)]
    async fn sync_data_flag_enables_durability_hook() {
        use crate::utils::atomic_write::{set_sync_data, sync_data_enabled};

        // Pin the env baseline off so we measure the flag's effect, not ambient
        // LIBRA_SYNC_DATA.
        let _env = test::ScopedEnvVar::set("LIBRA_SYNC_DATA", "0");

        // No flag: `parse_async` re-inits the hook from env (0), leaving it off
        // even though we seed the opposite here.
        set_sync_data(true);
        apply_runtime_flags_for_test(&["libra", "logfile", "info"]).unwrap();
        assert!(
            !sync_data_enabled(),
            "no --sync-data (env 0) should leave object fsync off"
        );

        // Both global placements enable it.
        for argv in [
            &["libra", "--sync-data", "logfile", "info"][..],
            &["libra", "logfile", "info", "--sync-data"][..],
        ] {
            set_sync_data(false);
            apply_runtime_flags_for_test(argv).unwrap();
            assert!(
                sync_data_enabled(),
                "--sync-data ({argv:?}) should enable object fsync"
            );
        }

        set_sync_data(false);
    }

    /// Scenario: the read policy (lore.md §0.8) resolves from `--offline` (→
    /// LocalOnly, overriding env) and `LIBRA_READ_POLICY` (baseline), and a run
    /// with neither resets to Auto.
    #[tokio::test(flavor = "current_thread")]
    #[serial(env)]
    async fn read_policy_resolves_from_flag_and_env() {
        use crate::utils::read_policy::{ReadPolicy, read_policy, set_read_policy};

        // No meaningful env (auto), no flag → Auto (also proves reset from a
        // stale value).
        {
            let _env = test::ScopedEnvVar::set("LIBRA_READ_POLICY", "auto");
            set_read_policy(ReadPolicy::LocalOnly);
            apply_runtime_flags_for_test(&["libra", "logfile", "info"]).unwrap();
            assert_eq!(
                read_policy(),
                ReadPolicy::Auto,
                "no flag/env resets to Auto"
            );

            // `--offline` → LocalOnly.
            set_read_policy(ReadPolicy::Auto);
            apply_runtime_flags_for_test(&["libra", "--offline", "logfile", "info"]).unwrap();
            assert_eq!(
                read_policy(),
                ReadPolicy::LocalOnly,
                "--offline → LocalOnly"
            );
        }

        // `LIBRA_READ_POLICY=remote` (no flag) → Remote.
        {
            let _env = test::ScopedEnvVar::set("LIBRA_READ_POLICY", "remote");
            set_read_policy(ReadPolicy::Auto);
            apply_runtime_flags_for_test(&["libra", "logfile", "info"]).unwrap();
            assert_eq!(read_policy(), ReadPolicy::Remote, "env remote → Remote");

            // `--offline` overrides the env baseline.
            set_read_policy(ReadPolicy::Auto);
            apply_runtime_flags_for_test(&["libra", "--offline", "logfile", "info"]).unwrap();
            assert_eq!(
                read_policy(),
                ReadPolicy::LocalOnly,
                "--offline overrides env remote"
            );
        }

        // A typo'd LIBRA_READ_POLICY is a hard error (must not silently be Auto).
        {
            let _env = test::ScopedEnvVar::set("LIBRA_READ_POLICY", "offilne");
            set_read_policy(ReadPolicy::Auto);
            assert!(
                apply_runtime_flags_for_test(&["libra", "logfile", "info"]).is_err(),
                "an invalid LIBRA_READ_POLICY must be a usage error"
            );
        }

        set_read_policy(ReadPolicy::Auto);
    }

    /// Scenario: `--max-connections` (lore.md §0.9) resolves flag > env >
    /// default, always resets, and rejects an invalid env value.
    #[tokio::test(flavor = "current_thread")]
    #[serial(env)]
    async fn max_connections_resolves_from_flag_and_env() {
        use crate::utils::resource_limits::{
            DEFAULT_MAX_CONNECTIONS, max_connections, set_max_connections,
        };

        // No flag / no env → default (also proves reset from a stale value).
        {
            let _env = test::ScopedEnvVar::set("LIBRA_MAX_CONNECTIONS", "");
            set_max_connections(3);
            apply_runtime_flags_for_test(&["libra", "logfile", "info"]).unwrap();
            assert_eq!(
                max_connections(),
                DEFAULT_MAX_CONNECTIONS,
                "reset to default"
            );

            // Flag wins.
            apply_runtime_flags_for_test(&["libra", "--max-connections", "5", "logfile", "info"])
                .unwrap();
            assert_eq!(max_connections(), 5, "--max-connections wins");
        }

        // Env baseline (no flag).
        {
            let _env = test::ScopedEnvVar::set("LIBRA_MAX_CONNECTIONS", "9");
            apply_runtime_flags_for_test(&["libra", "logfile", "info"]).unwrap();
            assert_eq!(max_connections(), 9, "env baseline");

            // Flag overrides env.
            apply_runtime_flags_for_test(&["libra", "--max-connections", "2", "logfile", "info"])
                .unwrap();
            assert_eq!(max_connections(), 2, "flag overrides env");
        }

        // Invalid env → usage error.
        {
            let _env = test::ScopedEnvVar::set("LIBRA_MAX_CONNECTIONS", "bogus");
            assert!(
                apply_runtime_flags_for_test(&["libra", "logfile", "info"]).is_err(),
                "invalid LIBRA_MAX_CONNECTIONS must error"
            );
        }

        set_max_connections(DEFAULT_MAX_CONNECTIONS);
    }

    /// Scenario: `libra help error-codes` (and its `errors` alias) should bypass
    /// clap and stream the bundled error-code reference. Tests cover the two valid
    /// spellings plus two negative cases — a different `help <topic>` and the global
    /// `--help` flag — so the matcher in [`is_error_codes_help_topic`] stays tight
    /// enough that we don't accidentally swallow other help requests.
    #[test]
    fn detects_help_error_codes_topic() {
        assert!(is_error_codes_help_topic(&[
            "libra".into(),
            "help".into(),
            "error-codes".into(),
        ]));
        assert!(is_error_codes_help_topic(&[
            "libra".into(),
            "help".into(),
            "errors".into(),
        ]));
        assert!(!is_error_codes_help_topic(&[
            "libra".into(),
            "help".into(),
            "status".into(),
        ]));
        assert!(!is_error_codes_help_topic(&[
            "libra".into(),
            "--help".into(),
        ]));
    }

    /// Scenario (Unix): paths embedded in conversion-hint messages must be
    /// shell-safe. POSIX shells require `'...'` quoting with `'\'\''` escapes for
    /// embedded single quotes; this test pins that rule using a path containing an
    /// apostrophe, the canonical breakage case.
    #[cfg(not(windows))]
    #[test]
    fn shell_quote_path_uses_posix_single_quote_escaping() {
        assert_eq!(
            shell_quote_path(Path::new("repo's path")),
            "'repo'\"'\"'s path'"
        );
    }

    /// Scenario (Windows): cmd.exe and PowerShell expect double-quoted paths and
    /// tolerate spaces inside them. This test pins the simpler Windows behaviour and
    /// exists as a sibling to the POSIX test so both platforms have explicit
    /// coverage when [`shell_quote_path`] is touched.
    #[cfg(windows)]
    #[test]
    fn shell_quote_path_uses_windows_double_quotes() {
        assert_eq!(
            shell_quote_path(Path::new(r"C:\Program Files\repo")),
            r#""C:\Program Files\repo""#
        );
    }

    #[test]
    fn literal_pathspecs_is_global_and_last_flag_wins() {
        let on = Cli::try_parse_from(["libra", "--literal-pathspecs", "status"]).unwrap();
        assert!(on.literal_pathspecs);
        assert!(!on.no_literal_pathspecs);

        let off = Cli::try_parse_from([
            "libra",
            "--literal-pathspecs",
            "--no-literal-pathspecs",
            "status",
        ])
        .unwrap();
        assert!(off.no_literal_pathspecs);

        // Libra accepts the flag after the subcommand (intentional vs Git).
        let after = Cli::try_parse_from(["libra", "add", "--literal-pathspecs", "."]).unwrap();
        assert!(after.literal_pathspecs);
    }

    fn os_argv(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter().map(std::ffi::OsString::from).collect()
    }

    fn parse_err(args: &[&str]) -> clap::Error {
        Cli::try_parse_from(args).expect_err("expected a clap parse failure")
    }

    #[test]
    fn declined_interactive_table_maps_add_interactive() {
        let argv = os_argv(&["libra", "add", "--interactive"]);
        let err = parse_err(&["libra", "add", "--interactive"]);
        let hit = lookup_declined_interactive(&argv, &err).expect("add --interactive");
        assert_eq!(hit.command, "add");
        assert_eq!(hit.docs_anchor, "D15");
    }

    #[test]
    fn declined_interactive_table_maps_add_dash_i_with_pathspec() {
        let argv = os_argv(&["libra", "add", "-i", "good.txt"]);
        let err = parse_err(&["libra", "add", "-i", "good.txt"]);
        let hit = lookup_declined_interactive(&argv, &err).expect("add -i path");
        assert_eq!(hit.command, "add");
        assert!(hit.nested.is_none());
    }

    #[test]
    fn declined_interactive_table_misses_unknown_add_flag() {
        let argv = os_argv(&["libra", "add", "--bogus"]);
        let err = parse_err(&["libra", "add", "--bogus"]);
        assert!(
            lookup_declined_interactive(&argv, &err).is_none(),
            "table-miss must stay a plain clap usage error"
        );
    }

    #[test]
    fn declined_interactive_table_omits_checkout_auto_advance() {
        assert!(
            !DECLINED_INTERACTIVE_FLAGS.iter().any(|entry| {
                entry.command == "checkout"
                    && (entry.flags.contains(&"--auto-advance")
                        || entry.flags.contains(&"--no-auto-advance"))
            }),
            "checkout --[no-]auto-advance must no longer appear in DECLINED_INTERACTIVE_FLAGS"
        );
    }

    #[test]
    fn declined_interactive_table_covers_every_docs_anchor() {
        assert!(!DECLINED_INTERACTIVE_FLAGS.is_empty());
        assert!(
            DECLINED_INTERACTIVE_FLAGS
                .iter()
                .all(|entry| entry.docs_anchor == "D15" || entry.docs_anchor == "D16")
        );
        // D16 (`rebase -r`) has graduated into a real implementation; remaining
        // entries are D15 interactive-mode refusals.
        assert!(
            DECLINED_INTERACTIVE_FLAGS
                .iter()
                .any(|entry| entry.docs_anchor == "D15")
        );
    }

    #[test]
    fn declined_interactive_table_omits_restore_patch() {
        assert!(
            !DECLINED_INTERACTIVE_FLAGS.iter().any(|entry| {
                entry.command == "restore"
                    && (entry.flags.contains(&"-p") || entry.flags.contains(&"--patch"))
            }),
            "restore -p/--patch must no longer appear in DECLINED_INTERACTIVE_FLAGS"
        );
    }

    #[test]
    fn declined_interactive_table_omits_checkout_patch() {
        assert!(
            !DECLINED_INTERACTIVE_FLAGS.iter().any(|entry| {
                entry.command == "checkout"
                    && (entry.flags.contains(&"-p") || entry.flags.contains(&"--patch"))
            }),
            "checkout -p/--patch must no longer appear in DECLINED_INTERACTIVE_FLAGS"
        );
    }

    #[test]
    fn declined_interactive_table_omits_commit_interactive_and_patch() {
        assert!(
            !DECLINED_INTERACTIVE_FLAGS
                .iter()
                .any(|entry| entry.command == "commit"),
            "commit -p/--patch/--interactive must no longer appear in DECLINED_INTERACTIVE_FLAGS"
        );
    }

    #[test]
    fn add_pathspec_from_file_conflicts_precede_declined_flags() {
        let interactive_argv =
            os_argv(&["libra", "add", "--pathspec-from-file=list", "--interactive"]);
        let interactive_err =
            parse_err(&["libra", "add", "--pathspec-from-file=list", "--interactive"]);
        let classified = classify_parse_error(&interactive_argv, &interactive_err);
        assert_eq!(classified.exit_code(), 129);
        assert_eq!(
            classified.message(),
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        );

        let short_i_argv = os_argv(&["libra", "add", "--pathspec-from-file", "list", "-i"]);
        let short_i_err = parse_err(&["libra", "add", "--pathspec-from-file", "list", "-i"]);
        let classified_short = classify_parse_error(&short_i_argv, &short_i_err);
        assert_eq!(classified_short.exit_code(), 129);
        assert_eq!(
            classified_short.message(),
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        );

        let edit_argv = os_argv(&["libra", "add", "--pathspec-from-file=list", "--edit"]);
        let edit_err = parse_err(&["libra", "add", "--pathspec-from-file=list", "--edit"]);
        let classified_edit = classify_parse_error(&edit_argv, &edit_err);
        assert_eq!(classified_edit.exit_code(), 129);
        assert_eq!(
            classified_edit.message(),
            "options '--pathspec-from-file' and '--edit' cannot be used together"
        );
    }

    #[test]
    fn add_pathspec_from_file_conflict_scan_stops_at_double_dash() {
        let after_dashdash_i = os_argv(&[
            "libra",
            "add",
            "--pathspec-from-file=list",
            "--",
            "--interactive",
        ]);
        assert!(lookup_add_pathspec_from_file_conflict(&after_dashdash_i).is_none());

        let after_dashdash_e =
            os_argv(&["libra", "add", "--pathspec-from-file=list", "--", "--edit"]);
        assert!(lookup_add_pathspec_from_file_conflict(&after_dashdash_e).is_none());

        let file_named_flag = os_argv(&["libra", "add", "--pathspec-from-file", "--interactive"]);
        assert!(lookup_add_pathspec_from_file_conflict(&file_named_flag).is_none());
    }

    #[test]
    fn sanitize_git_dir_stops_at_subcommand() {
        let rev_parse = os_argv(&["libra", "rev-parse", "--git-dir", "--json"]);
        assert_eq!(sanitize_git_dir_and_work_tree_argv(&rev_parse), rev_parse);

        let leading = os_argv(&[
            "libra",
            "-C",
            "/tmp",
            "--git-dir",
            "--json",
            "rev-parse",
            "--git-dir",
        ]);
        assert_eq!(
            sanitize_git_dir_and_work_tree_argv(&leading),
            os_argv(&["libra", "-C", "/tmp", "rev-parse", "--git-dir"])
        );

        let with_root_c = os_argv(&[
            "libra",
            "-c",
            "--git-dir",
            "--work-tree",
            "/tmp/wt",
            "status",
        ]);
        assert_eq!(
            sanitize_git_dir_and_work_tree_argv(&with_root_c),
            os_argv(&["libra", "-c", "--git-dir", "status"])
        );
    }

    #[test]
    fn extract_git_dir_leaves_subcommand_git_dir_flag_intact() {
        let argv = os_argv(&["libra", "rev-parse", "--git-dir"]);
        let out = extract_git_dir_and_work_tree_overrides(argv.clone(), &Cli::command())
            .expect("rev-parse");
        assert_eq!(out, argv);
    }

    #[tokio::test]
    async fn reset_recovery_guard_classifies_every_command() {
        use std::collections::BTreeSet;

        use crate::internal::worktree_io::recovery::{
            IndexBackupRecord, ResetRecoveryManifest, ResetRecoveryPhase,
            write_manifest_atomic_fsync,
        };

        // 1. Recursively collect every top-level command name from `Cli::command()`
        //    so adding a new command cannot silently bypass the guard table.
        let root_cmd = <Cli as CommandFactory>::command();
        let mut discovered_top_level: BTreeSet<String> = BTreeSet::new();
        let mut discovered_subcommands: BTreeSet<String> = BTreeSet::new();
        fn walk_cmd(cmd: &clap::Command, prefix: &str, out: &mut BTreeSet<String>) {
            let name = cmd.get_name();
            if name == "help" {
                return;
            }
            let path = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix} {name}")
            };
            out.insert(path.clone());
            for sub in cmd.get_subcommands() {
                walk_cmd(sub, &path, out);
            }
        }
        for sub in root_cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            discovered_top_level.insert(sub.get_name().to_string());
            walk_cmd(sub, "", &mut discovered_subcommands);
        }

        // Prepare a temporary gitdir with an incomplete `reset --hard` manifest.
        let tmp = tempfile::tempdir().expect("tempdir for reset recovery guard test");
        let gitdir = tmp.path().join(".libra");
        let test_uuid = "11111111-2222-4333-8444-555555555555";
        let manifest = ResetRecoveryManifest {
            version: 1,
            op_uuid: test_uuid.to_string(),
            outer_op_id: None,
            workspace_id: "main".to_string(),
            phase: ResetRecoveryPhase::Installed,
            external_ref_conflict: false,
            ref_kind: "branch".to_string(),
            branch_name: Some("main".to_string()),
            old_oid: "a".repeat(40),
            target_oid: "b".repeat(40),
            target_ref_str: "HEAD".to_string(),
            index_backup: IndexBackupRecord {
                existed: false,
                backup_rel_path: None,
                pre_identity: None,
                post_identity: None,
            },
            resources: Vec::new(),
            removed_empty_dirs: Vec::new(),
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let manifest_path =
            write_manifest_atomic_fsync(&gitdir, &manifest).expect("write incomplete manifest");

        // 2. Explicit classification matrix covering EVERY top-level command
        //    and every read/write split branch from ADR-WC-02 §5.
        //    Tuple: (top_level_name, argv, expected_blocked)
        let cases: Vec<(&str, Vec<&str>, bool)> = vec![
            // Reset: normal blocked; --recover allowed
            ("reset", vec!["libra", "reset", "--hard"], true),
            ("reset", vec!["libra", "reset", "--mixed"], true),
            ("reset", vec!["libra", "reset", "--soft", "HEAD"], true),
            (
                "reset",
                vec!["libra", "reset", "--recover", "--list"],
                false,
            ),
            (
                "reset",
                vec!["libra", "reset", "--recover", test_uuid],
                false,
            ),
            (
                "reset",
                vec!["libra", "reset", "--recover", test_uuid, "--confirm", "f"],
                false,
            ),
            // Status: always blocked
            ("status", vec!["libra", "status"], true),
            ("status", vec!["libra", "status", "--short"], true),
            // Worktree mutations & dry-run previews
            ("add", vec!["libra", "add", "a.txt"], true),
            ("add", vec!["libra", "add", "--dry-run", "a.txt"], false),
            ("rm", vec!["libra", "rm", "a.txt"], true),
            ("rm", vec!["libra", "rm", "--dry-run", "a.txt"], false),
            ("mv", vec!["libra", "mv", "a.txt", "b.txt"], true),
            (
                "mv",
                vec!["libra", "mv", "--dry-run", "a.txt", "b.txt"],
                false,
            ),
            ("clean", vec!["libra", "clean", "-f"], true),
            ("clean", vec!["libra", "clean", "-n"], false),
            ("restore", vec!["libra", "restore", "a.txt"], true),
            ("checkout", vec!["libra", "checkout", "main"], true),
            ("switch", vec!["libra", "switch", "main"], true),
            ("apply", vec!["libra", "apply", "p.patch"], true),
            (
                "update-index",
                vec!["libra", "update-index", "--refresh"],
                true,
            ),
            ("hydrate", vec!["libra", "hydrate", "a.txt"], true),
            ("mergetool", vec!["libra", "mergetool"], true),
            ("rerere", vec!["libra", "rerere"], true),
            ("read-tree", vec!["libra", "read-tree", "HEAD"], true),
            (
                "merge-file",
                vec!["libra", "merge-file", "a", "b", "c"],
                true,
            ),
            ("dirty", vec!["libra", "dirty", "--list"], false),
            ("dirty", vec!["libra", "dirty", "a.txt"], true),
            ("sparse-view", vec!["libra", "sparse-view", "list"], false),
            ("sparse-view", vec!["libra", "sparse-view", "status"], false),
            ("sparse-view", vec!["libra", "sparse-view", "disable"], true),
            (
                "sparse-checkout",
                vec!["libra", "sparse-checkout", "list"],
                false,
            ),
            (
                "sparse-checkout",
                vec!["libra", "sparse-checkout", "check-rules"],
                false,
            ),
            (
                "sparse-checkout",
                vec!["libra", "sparse-checkout", "disable"],
                true,
            ),
            ("layer", vec!["libra", "layer", "list"], false),
            ("layer", vec!["libra", "layer", "status"], false),
            (
                "layer",
                vec!["libra", "layer", "add", "--source", "s", "x"],
                true,
            ),
            ("symbolic-ref", vec!["libra", "symbolic-ref", "HEAD"], false),
            (
                "symbolic-ref",
                vec!["libra", "symbolic-ref", "HEAD", "refs/heads/main"],
                true,
            ),
            // Composite / sequencer / remote sync
            ("commit", vec!["libra", "commit", "-m", "msg"], true),
            ("commit", vec!["libra", "commit", "--dry-run"], false),
            ("commit", vec!["libra", "commit", "--porcelain"], false),
            ("merge", vec!["libra", "merge", "side"], true),
            ("merge", vec!["libra", "merge", "--dry-run", "side"], false),
            ("rebase", vec!["libra", "rebase", "main"], true),
            ("cherry-pick", vec!["libra", "cherry-pick", "HEAD"], true),
            ("revert", vec!["libra", "revert", "HEAD"], true),
            ("am", vec!["libra", "am", "p.patch"], true),
            ("bisect", vec!["libra", "bisect", "log"], false),
            ("bisect", vec!["libra", "bisect", "view"], false),
            ("bisect", vec!["libra", "bisect", "terms"], false),
            ("bisect", vec!["libra", "bisect", "start"], true),
            ("fetch", vec!["libra", "fetch"], true),
            ("pull", vec!["libra", "pull"], true),
            ("stash", vec!["libra", "stash", "list"], false),
            ("stash", vec!["libra", "stash", "show"], false),
            ("stash", vec!["libra", "stash", "push"], true),
            ("automation", vec!["libra", "automation", "list"], false),
            ("automation", vec!["libra", "automation", "history"], false),
            ("automation", vec!["libra", "automation", "run"], true),
            ("sandbox", vec!["libra", "sandbox", "status"], true),
            // Repository refs / plumbing / storage
            ("branch", vec!["libra", "branch", "new-br"], true),
            ("tag", vec!["libra", "tag", "--list"], false),
            ("tag", vec!["libra", "tag", "v1"], true),
            ("remote", vec!["libra", "remote", "-v"], false),
            (
                "remote",
                vec![
                    "libra",
                    "remote",
                    "add",
                    "origin",
                    "https://example.invalid/r.git",
                ],
                true,
            ),
            ("reflog", vec!["libra", "reflog", "show"], false),
            ("reflog", vec!["libra", "reflog", "expire"], true),
            ("notes", vec!["libra", "notes", "list"], false),
            ("notes", vec!["libra", "notes", "add", "-m", "hi"], true),
            (
                "update-ref",
                vec!["libra", "update-ref", "refs/heads/x", "HEAD"],
                true,
            ),
            ("replace", vec!["libra", "replace", "-l"], true),
            ("push", vec!["libra", "push"], true),
            ("fast-import", vec!["libra", "fast-import"], true),
            ("write-tree", vec!["libra", "write-tree"], true),
            ("mktree", vec!["libra", "mktree"], true),
            (
                "commit-tree",
                vec!["libra", "commit-tree", "deadbeef"],
                true,
            ),
            (
                "pack-objects",
                vec!["libra", "pack-objects", "--stdout"],
                true,
            ),
            (
                "multi-pack-index",
                vec!["libra", "multi-pack-index", "write"],
                true,
            ),
            (
                "bundle",
                vec!["libra", "bundle", "create", "a.bundle", "HEAD"],
                true,
            ),
            ("lfs", vec!["libra", "lfs", "track"], true),
            ("deps", vec!["libra", "deps", "list"], true),
            (
                "metadata",
                vec!["libra", "metadata", "get", "--repo", "k"],
                true,
            ),
            (
                "revision",
                vec!["libra", "revision", "find", "-n", "1"],
                true,
            ),
            (
                "alternates",
                vec!["libra", "alternates", "prune", "--dry-run"],
                false,
            ),
            (
                "alternates",
                vec!["libra", "alternates", "add", "/tmp/x"],
                true,
            ),
            ("cache", vec!["libra", "cache", "info"], false),
            ("cache", vec!["libra", "cache", "evict", "--dry-run"], false),
            ("cache", vec!["libra", "cache", "evict"], true),
            // Self-bounded commands
            ("op", vec!["libra", "op", "log"], false),
            ("op", vec!["libra", "op", "show", "@{0}"], false),
            ("op", vec!["libra", "op", "doctor"], false),
            ("op", vec!["libra", "op", "doctor", "--fix"], true),
            ("op", vec!["libra", "op", "reconcile", "--dry-run"], false),
            ("op", vec!["libra", "op", "reconcile"], true),
            (
                "op",
                vec!["libra", "op", "restore", "@{0}", "--dry-run"],
                false,
            ),
            ("op", vec!["libra", "op", "restore", "@{0}"], true),
            (
                "op",
                vec!["libra", "op", "undo", "@{0}", "--dry-run"],
                false,
            ),
            ("op", vec!["libra", "op", "undo", "@{0}"], true),
            (
                "op",
                vec!["libra", "op", "redo", "@{0}", "--dry-run"],
                false,
            ),
            ("op", vec!["libra", "op", "redo", "@{0}"], true),
            (
                "op",
                vec![
                    "libra",
                    "op",
                    "revert",
                    "@{0}",
                    "--parent",
                    "@{1}",
                    "--dry-run",
                ],
                false,
            ),
            (
                "op",
                vec!["libra", "op", "revert", "@{0}", "--parent", "@{1}"],
                true,
            ),
            ("worktree", vec!["libra", "worktree", "list"], false),
            ("worktree", vec!["libra", "worktree", "doctor"], false),
            ("worktree", vec!["libra", "worktree", "add", "wt1"], true),
            (
                "worktree",
                vec![
                    "libra",
                    "worktree",
                    "move",
                    "--from-path",
                    "/a",
                    "--path",
                    "/b",
                ],
                true,
            ),
            (
                "worktree",
                vec!["libra", "worktree", "remove", "--path", "/a"],
                true,
            ),
            (
                "worktree",
                vec![
                    "libra",
                    "worktree",
                    "remove",
                    "--delete-dir",
                    "--path",
                    "/a",
                ],
                true,
            ),
            ("config", vec!["libra", "config", "--list"], false),
            (
                "config",
                vec!["libra", "config", "set", "user.name", "A"],
                true,
            ),
            ("hash-object", vec!["libra", "hash-object", "a.txt"], false),
            (
                "hash-object",
                vec!["libra", "hash-object", "-w", "a.txt"],
                true,
            ),
            ("index-pack", vec!["libra", "index-pack", "a.pack"], true),
            ("gc", vec!["libra", "gc"], true),
            ("prune", vec!["libra", "prune"], true),
            ("prune", vec!["libra", "prune", "--dry-run"], false),
            ("repack", vec!["libra", "repack"], true),
            ("pack-refs", vec!["libra", "pack-refs"], true),
            (
                "commit-graph",
                vec!["libra", "commit-graph", "verify"],
                false,
            ),
            ("commit-graph", vec!["libra", "commit-graph", "write"], true),
            ("submodule", vec!["libra", "submodule", "status"], false),
            ("submodule", vec!["libra", "submodule", "summary"], false),
            (
                "submodule",
                vec!["libra", "submodule", "update", "--init"],
                true,
            ),
            ("maintenance", vec!["libra", "maintenance", "run"], true),
            (
                "file",
                vec!["libra", "file", "obliterate", "deadbeef"],
                true,
            ),
            ("cloud", vec!["libra", "cloud", "status"], false),
            ("cloud", vec!["libra", "cloud", "sync"], false),
            (
                "cloud",
                vec!["libra", "cloud", "restore", "--repo-id", "r1"],
                true,
            ),
            ("service", vec!["libra", "service", "status"], false),
            ("service", vec!["libra", "service", "events"], false),
            ("service", vec!["libra", "service", "run"], true),
            ("agent", vec!["libra", "agent", "status"], false),
            (
                "agent",
                vec!["libra", "agent", "hooks", "claude-code", "stop"],
                false,
            ),
            ("agent", vec!["libra", "agent", "clean"], true),
            ("review", vec!["libra", "review"], true),
            ("investigate", vec!["libra", "investigate", "list"], true),
            // Allowed diagnostics, hooks, global/out-of-repo & pure reads
            ("hooks", vec!["libra", "hooks", "claude", "stop"], false),
            ("receive-pack", vec!["libra", "receive-pack", "."], false),
            ("upload-pack", vec!["libra", "upload-pack", "."], false),
            ("fsck", vec!["libra", "fsck"], false),
            ("receive-pack", vec!["libra", "receive-pack", "."], false),
            ("upload-pack", vec!["libra", "upload-pack", "."], false),
            ("init", vec!["libra", "init"], false),
            (
                "clone",
                vec!["libra", "clone", "https://example.invalid/r.git"],
                false,
            ),
            ("auth", vec!["libra", "auth", "status"], false),
            ("login", vec!["libra", "login"], false),
            ("logout", vec!["libra", "logout"], false),
            ("credential", vec!["libra", "credential", "fill"], false),
            ("log", vec!["libra", "log"], false),
            ("logfile", vec!["libra", "logfile", "info"], false),
            ("ui", vec!["libra", "ui"], false),
            ("upgrade", vec!["libra", "upgrade"], false),
            ("ls-files", vec!["libra", "ls-files"], false),
            ("ls-tree", vec!["libra", "ls-tree", "HEAD"], false),
            ("ls-remote", vec!["libra", "ls-remote", "origin"], false),
            ("show-ref", vec!["libra", "show-ref"], false),
            ("show-branch", vec!["libra", "show-branch"], false),
            ("for-each-ref", vec!["libra", "for-each-ref"], false),
            ("rev-parse", vec!["libra", "rev-parse", "HEAD"], false),
            ("rev-list", vec!["libra", "rev-list", "HEAD"], false),
            ("diff", vec!["libra", "diff"], false),
            (
                "range-diff",
                vec!["libra", "range-diff", "HEAD~1...HEAD"],
                false,
            ),
            ("diff-tree", vec!["libra", "diff-tree", "HEAD"], false),
            ("diff-index", vec!["libra", "diff-index", "HEAD"], false),
            ("diff-files", vec!["libra", "diff-files"], false),
            ("diff-pairs", vec!["libra", "diff-pairs", "-z"], false),
            (
                "merge-base",
                vec!["libra", "merge-base", "HEAD", "HEAD"],
                false,
            ),
            (
                "merge-tree",
                vec!["libra", "merge-tree", "main", "topic"],
                true,
            ),
            (
                "merge-tree",
                vec![
                    "libra",
                    "merge-tree",
                    "--trivial-merge",
                    "base",
                    "main",
                    "topic",
                ],
                false,
            ),
            (
                "checkout-index",
                vec!["libra", "checkout-index", "-a"],
                true,
            ),
            ("mktag", vec!["libra", "mktag"], true),
            ("fmt-merge-msg", vec!["libra", "fmt-merge-msg"], false),
            ("grep", vec!["libra", "grep", "pat"], false),
            ("blame", vec!["libra", "blame", "a.txt"], false),
            ("describe", vec!["libra", "describe"], false),
            ("name-rev", vec!["libra", "name-rev", "HEAD"], false),
            ("show", vec!["libra", "show"], false),
            ("shortlog", vec!["libra", "shortlog"], false),
            ("cat-file", vec!["libra", "cat-file", "-t", "HEAD"], false),
            (
                "check-ignore",
                vec!["libra", "check-ignore", "a.txt"],
                false,
            ),
            (
                "check-attr",
                vec!["libra", "check-attr", "text", "a.txt"],
                false,
            ),
            (
                "check-mailmap",
                vec!["libra", "check-mailmap", "A <a@b>"],
                false,
            ),
            ("fast-export", vec!["libra", "fast-export"], false),
            ("archive", vec!["libra", "archive", "HEAD"], false),
            ("format-patch", vec!["libra", "format-patch", "-1"], false),
            ("mailinfo", vec!["libra", "mailinfo", "msg", "patch"], false),
            (
                "verify-commit",
                vec!["libra", "verify-commit", "HEAD"],
                false,
            ),
            ("verify-pack", vec!["libra", "verify-pack", "a.idx"], false),
            ("count-objects", vec!["libra", "count-objects"], false),
            ("completions", vec!["libra", "completions", "bash"], false),
            ("version", vec!["libra", "version"], false),
            ("open", vec!["libra", "open"], false),
            (
                "mega2",
                vec![
                    "libra",
                    "mega2",
                    "browser",
                    "--server",
                    "http://127.0.0.1:8000",
                ],
                false,
            ),
            ("whoami", vec!["libra", "whoami"], false),
            ("memory", vec!["libra", "memory", "list"], false),
            ("var", vec!["libra", "var", "-l"], false),
        ];

        #[cfg(feature = "fastcdc")]
        let mut cases = cases;
        #[cfg(feature = "fastcdc")]
        cases.push(("media", vec!["libra", "media", "inspect", "a"], true));

        let covered_top_level: BTreeSet<String> = cases
            .iter()
            .map(|(name, _, _)| (*name).to_string())
            .collect();
        let missing_top_level: Vec<_> = discovered_top_level
            .difference(&covered_top_level)
            .cloned()
            .collect();
        assert!(
            missing_top_level.is_empty(),
            "top-level CLI commands missing from reset-recovery guard matrix: {missing_top_level:?} (discovered {} subcommand paths)",
            discovered_subcommands.len()
        );

        let mut parse_errors = Vec::new();
        let mut parsed_cases = Vec::new();
        for (label, argv, expect_blocked) in cases {
            match Cli::try_parse_from(&argv) {
                Ok(parsed) => parsed_cases.push((label, argv, expect_blocked, parsed)),
                Err(err) => parse_errors.push(format!("{label} ({argv:?}): {err}")),
            }
        }
        assert!(
            parse_errors.is_empty(),
            "failed to parse guard matrix cases:\n{}",
            parse_errors.join("\n---\n")
        );

        for (_label, argv, expect_blocked, parsed) in parsed_cases {
            let result = enforce_reset_recovery_guard(&parsed.command, &gitdir).await;
            if expect_blocked {
                let err = result.expect_err(&format!(
                    "expected {argv:?} to be blocked by incomplete reset recovery"
                ));
                assert_eq!(
                    err.stable_code(),
                    crate::utils::error::StableErrorCode::ConflictOperationBlocked,
                    "wrong stable code for {argv:?}: {err:?}"
                );
                assert_eq!(err.exit_code(), 128, "wrong exit code for {argv:?}");
                let rendered = err.to_string();
                assert!(
                    rendered.contains(test_uuid),
                    "error for {argv:?} must include operation UUID: {rendered}"
                );
                assert!(
                    rendered.contains(&manifest_path.display().to_string()),
                    "error for {argv:?} must include manifest path: {rendered}"
                );
            } else {
                result.unwrap_or_else(|err| {
                    panic!("expected {argv:?} to be allowed during reset recovery, got {err:?}")
                });
            }
        }
    }

    #[test]
    fn rl01_rewrite_dash_number() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let input: Vec<std::ffi::OsString> = ["libra", "rev-list", "-1q", "HEAD"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        let expected: Vec<std::ffi::OsString> = ["libra", "rev-list", "--max-count=1q", "HEAD"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert_eq!(rewrite_rev_list_count_args(input, &root_cmd), expected);
    }

    #[test]
    fn rl01_rewrite_skips_separated_value() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let input: Vec<std::ffi::OsString> =
            ["libra", "rev-list", "-n", "-1", "--skip", "-2", "HEAD"]
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect();
        assert_eq!(rewrite_rev_list_count_args(input.clone(), &root_cmd), input);
    }

    #[test]
    fn rl01_rewrite_skips_cluster_value() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let input: Vec<std::ffi::OsString> = ["libra", "rev-list", "-in", "-1", "HEAD"]
            .into_iter()
            .map(std::ffi::OsString::from)
            .collect();
        assert_eq!(rewrite_rev_list_count_args(input.clone(), &root_cmd), input);
    }

    fn os_vec(args: &[&str]) -> Vec<std::ffi::OsString> {
        args.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn cg01_bare_key_short_default_1() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "-d", "fallback"]),
            &root_cmd,
        );
        assert_eq!(out.get(3).and_then(|s| s.to_str()), Some("-d"));
        assert!(!out.iter().any(|s| s == "--"));
    }

    #[test]
    fn cg01_bare_key_short_default_2() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "-d", "fallback"]),
            &root_cmd,
        );
        assert_eq!(out.get(4).and_then(|s| s.to_str()), Some("fallback"));
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn cg01_bare_key_long_default_1() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "--default", "fallback"]),
            &root_cmd,
        );
        assert_eq!(out.get(3).and_then(|s| s.to_str()), Some("--default"));
        assert!(!out.iter().any(|s| s == "--"));
    }

    #[test]
    fn cg01_bare_key_long_default_2() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "--default", "fallback"]),
            &root_cmd,
        );
        assert_eq!(out.get(4).and_then(|s| s.to_str()), Some("fallback"));
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn cg01_bare_key_default_equals_1() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "--default=fallback"]),
            &root_cmd,
        );
        assert_eq!(
            out.get(3).and_then(|s| s.to_str()),
            Some("--default=fallback")
        );
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn cg01_bare_key_default_equals_2() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "--default=fallback"]),
            &root_cmd,
        );
        assert!(!out.iter().any(|s| s == "--"));
    }

    #[test]
    fn cg01_bare_key_short_default_attached_1() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "-dfallback"]),
            &root_cmd,
        );
        assert_eq!(out.get(3).and_then(|s| s.to_str()), Some("-dfallback"));
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn cg01_bare_key_short_default_attached_2() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        let out = normalize_legacy_config_argv(
            os_vec(&["libra", "config", "user.missing", "-dfallback"]),
            &root_cmd,
        );
        assert!(!out.iter().any(|s| s == "--"));
    }

    #[test]
    fn cg02_read_only_operation_class_1() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        for raw in [
            vec!["libra", "config", "--default", "fallback", "user.missing"],
            vec!["libra", "config", "user.missing", "--default", "fallback"],
            vec!["libra", "config", "user.missing", "-d", "fallback"],
            vec!["libra", "config", "user.missing", "--default=fallback"],
            vec!["libra", "config", "user.missing", "-dfallback"],
        ] {
            let norm = normalize_legacy_config_argv(os_vec(&raw), &root_cmd);
            let prepared = prepare_config_argv_for_clap(norm, &root_cmd);
            let cli = Cli::try_parse_from(prepared).expect("bare default read parses");
            let Commands::Config(cfg) = &cli.command else {
                panic!("expected Commands::Config");
            };
            assert!(
                config_command_is_read_only(cfg),
                "expected config_command_is_read_only=true for {raw:?}"
            );
        }
    }

    #[tokio::test]
    async fn cg02_read_only_operation_class_2() {
        let root_cmd = <Cli as clap::CommandFactory>::command();
        for raw in [
            vec!["libra", "config", "--default", "fallback", "user.missing"],
            vec!["libra", "config", "user.missing", "--default", "fallback"],
            vec!["libra", "config", "user.missing", "-d", "fallback"],
            vec!["libra", "config", "user.missing", "--default=fallback"],
            vec!["libra", "config", "user.missing", "-dfallback"],
        ] {
            let norm = normalize_legacy_config_argv(os_vec(&raw), &root_cmd);
            let prepared = prepare_config_argv_for_clap(norm, &root_cmd);
            let cli = Cli::try_parse_from(prepared).expect("bare default read parses");
            assert_eq!(
                operation_class_for_command(&cli.command, cli.quiet || cli.machine).await,
                crate::internal::operation::MutationClass::ReadOnly,
                "expected MutationClass::ReadOnly for {raw:?}"
            );
        }
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 (CO-05 / CO-06 / CO-07): Root `-c` clap & argv rewrite tests
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn cfg05_root_capture() {
        let cli = Cli::try_parse_from(["libra", "-c", "user.name=Alice", "status"])
            .expect("root -c before subcommand must parse");
        assert_eq!(cli.config_overrides, vec!["user.name=Alice"]);
        assert!(matches!(cli.command, Commands::Status(_)));

        let repeated = Cli::try_parse_from(["libra", "-c", "core.a=1", "-ccore.b=2", "status"])
            .expect("repeated root -c before subcommand must parse");
        assert_eq!(repeated.config_overrides, vec!["core.a=1", "core.b=2"]);
        assert!(matches!(repeated.command, Commands::Status(_)));
    }

    #[test]
    fn cfg05_not_global() {
        let root = build_cli_command();
        let arg = root
            .get_arguments()
            .find(|arg| arg.get_short() == Some('c'))
            .expect("root command must define short option -c");
        assert_eq!(arg.get_id().as_str(), "config_overrides");
        assert!(
            !arg.is_global_set(),
            "root -c must NOT set global = true so subcommands keep local -c"
        );
        assert!(
            arg.get_long().is_none(),
            "root -c must NOT define a long alias (--c or --config)"
        );
    }

    #[test]
    fn cfg05_clap_tree() {
        let root = build_cli_command();
        root.debug_assert();
    }

    #[test]
    fn cfg05_root_help() {
        let mut root = build_cli_command();
        let short_help = root.render_help().to_string();
        let long_help = root.render_long_help().to_string();
        assert!(
            short_help.contains("-c <key>=<value>"),
            "short root help must render `-c <key>=<value>`: {short_help}"
        );
        assert!(
            long_help.contains("-c <key>=<value>"),
            "long root help must render `-c <key>=<value>`: {long_help}"
        );
        assert!(
            long_help.contains("libra -c <key>=<value>"),
            "root help examples must include `libra -c <key>=<value>`: {long_help}"
        );
    }

    #[test]
    fn cfg06_separate() {
        let cli = Cli::try_parse_from(["libra", "-c", "core.sample=hello", "status"])
            .expect("separate `-c key=value` must parse");
        assert_eq!(cli.config_overrides, vec!["core.sample=hello"]);
        let parsed = crate::internal::config::CliConfigOverrides::parse_all(&cli.config_overrides)
            .expect("separate override must parse cleanly");
        assert_eq!(
            parsed.get_last("core.sample").map(|e| e.value.as_str()),
            Some("hello")
        );
    }

    #[test]
    fn cfg06_joined() {
        let cli = Cli::try_parse_from(["libra", "-ccore.sample=hello", "status"])
            .expect("joined `-ckey=value` must parse");
        assert_eq!(cli.config_overrides, vec!["core.sample=hello"]);
        let parsed = crate::internal::config::CliConfigOverrides::parse_all(&cli.config_overrides)
            .expect("joined override must parse cleanly");
        assert_eq!(
            parsed.get_last("core.sample").map(|e| e.value.as_str()),
            Some("hello")
        );
    }

    #[test]
    fn cfg06_hyphen_value() {
        let cli = Cli::try_parse_from([
            "libra",
            "-c",
            "core.short=-v",
            "-ccore.long=--no-ff",
            "-c",
            "core.dash=-",
            "status",
        ])
        .expect("hyphen-leading values must parse as override values, not flags");
        assert_eq!(
            cli.config_overrides,
            vec!["core.short=-v", "core.long=--no-ff", "core.dash=-"]
        );
        let parsed = crate::internal::config::CliConfigOverrides::parse_all(&cli.config_overrides)
            .expect("hyphen values must parse cleanly");
        assert_eq!(
            parsed.get_last("core.short").map(|e| e.value.as_str()),
            Some("-v")
        );
        assert_eq!(
            parsed.get_last("core.long").map(|e| e.value.as_str()),
            Some("--no-ff")
        );
        assert_eq!(
            parsed.get_last("core.dash").map(|e| e.value.as_str()),
            Some("-")
        );
    }

    #[test]
    fn cfg07_log_number() {
        let baseline = rewrite_short_number_args(os_vec(&["libra", "log", "-1"]), "log");
        assert_eq!(baseline, os_vec(&["libra", "log", "-n", "1"]));

        let separate =
            rewrite_short_number_args(os_vec(&["libra", "-c", "core.a=-1", "log", "-1"]), "log");
        assert_eq!(
            separate,
            os_vec(&["libra", "-c", "core.a=-1", "log", "-n", "1"])
        );
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined =
            rewrite_short_number_args(os_vec(&["libra", "-ccore.a=1", "log", "-1"]), "log");
        assert_eq!(joined, os_vec(&["libra", "-ccore.a=1", "log", "-n", "1"]));
        assert_eq!(&joined[2..], &baseline[1..]);
    }

    #[test]
    fn cfg07_reflog_number() {
        let baseline = rewrite_short_number_args(os_vec(&["libra", "reflog", "-1"]), "reflog");
        assert_eq!(baseline, os_vec(&["libra", "reflog", "-n", "1"]));

        let separate = rewrite_short_number_args(
            os_vec(&["libra", "-c", "core.a=1", "reflog", "-1"]),
            "reflog",
        );
        assert_eq!(
            separate,
            os_vec(&["libra", "-c", "core.a=1", "reflog", "-n", "1"])
        );
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined =
            rewrite_short_number_args(os_vec(&["libra", "-ccore.a=1", "reflog", "-1"]), "reflog");
        assert_eq!(
            joined,
            os_vec(&["libra", "-ccore.a=1", "reflog", "-n", "1"])
        );
        assert_eq!(&joined[2..], &baseline[1..]);
    }

    #[test]
    fn cfg07_format_patch_number() {
        let baseline = rewrite_short_number_args_to(
            os_vec(&["libra", "format-patch", "-1"]),
            "format-patch",
            "--last-n",
        );
        assert_eq!(
            baseline,
            os_vec(&["libra", "format-patch", "--last-n", "1"])
        );

        let separate = rewrite_short_number_args_to(
            os_vec(&["libra", "-c", "core.a=1", "format-patch", "-1"]),
            "format-patch",
            "--last-n",
        );
        assert_eq!(
            separate,
            os_vec(&["libra", "-c", "core.a=1", "format-patch", "--last-n", "1"])
        );
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined = rewrite_short_number_args_to(
            os_vec(&["libra", "-ccore.a=1", "format-patch", "-1"]),
            "format-patch",
            "--last-n",
        );
        assert_eq!(
            joined,
            os_vec(&["libra", "-ccore.a=1", "format-patch", "--last-n", "1"])
        );
        assert_eq!(&joined[2..], &baseline[1..]);
    }

    #[test]
    fn cfg07_index_pack() {
        let baseline = rewrite_index_pack_progress_args(os_vec(&[
            "libra",
            "index-pack",
            "--progress",
            "pack.idx",
        ]));
        assert_eq!(
            baseline,
            os_vec(&["libra", "index-pack", "--progress=text", "pack.idx"])
        );

        let separate = rewrite_index_pack_progress_args(os_vec(&[
            "libra",
            "-c",
            "core.a=1",
            "index-pack",
            "--progress",
            "pack.idx",
        ]));
        assert_eq!(
            separate,
            os_vec(&[
                "libra",
                "-c",
                "core.a=1",
                "index-pack",
                "--progress=text",
                "pack.idx",
            ])
        );
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined_no_progress = rewrite_index_pack_progress_args(os_vec(&[
            "libra",
            "-ccore.a=1",
            "index-pack",
            "--no-progress",
            "pack.idx",
        ]));
        assert_eq!(
            joined_no_progress,
            os_vec(&[
                "libra",
                "-ccore.a=1",
                "index-pack",
                "--progress=none",
                "pack.idx",
            ])
        );
    }

    #[test]
    fn cfg07_reset() {
        let baseline =
            rewrite_reset_pathspec_separator_args(os_vec(&["libra", "reset", "--", "file.txt"]));
        let separate = rewrite_reset_pathspec_separator_args(os_vec(&[
            "libra", "-c", "core.a=1", "reset", "--", "file.txt",
        ]));
        assert_eq!(&separate[..3], &os_vec(&["libra", "-c", "core.a=1"])[..]);
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined = rewrite_reset_pathspec_separator_args(os_vec(&[
            "libra",
            "-ccore.a=1",
            "reset",
            "--",
            "file.txt",
        ]));
        assert_eq!(&joined[..2], &os_vec(&["libra", "-ccore.a=1"])[..]);
        assert_eq!(&joined[2..], &baseline[1..]);
    }

    #[test]
    fn cfg07_show() {
        let baseline =
            rewrite_show_pathspec_separator_args(os_vec(&["libra", "show", "--", "file.txt"]));
        let separate = rewrite_show_pathspec_separator_args(os_vec(&[
            "libra", "-c", "core.a=1", "show", "--", "file.txt",
        ]));
        assert_eq!(&separate[..3], &os_vec(&["libra", "-c", "core.a=1"])[..]);
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined = rewrite_show_pathspec_separator_args(os_vec(&[
            "libra",
            "-ccore.a=1",
            "show",
            "--",
            "file.txt",
        ]));
        assert_eq!(&joined[..2], &os_vec(&["libra", "-ccore.a=1"])[..]);
        assert_eq!(&joined[2..], &baseline[1..]);
    }

    #[test]
    fn cfg07_stash() {
        let baseline =
            rewrite_bare_stash_args(os_vec(&["libra", "stash"])).expect("baseline bare stash");
        assert_eq!(baseline, os_vec(&["libra", "stash", "push"]));

        let separate = rewrite_bare_stash_args(os_vec(&["libra", "-c", "core.a=1", "stash"]))
            .expect("bare stash with separate -c");
        assert_eq!(
            separate,
            os_vec(&["libra", "-c", "core.a=1", "stash", "push"])
        );
        assert_eq!(&separate[3..], &baseline[1..]);

        let joined =
            rewrite_bare_stash_args(os_vec(&["libra", "-ccore.a=1", "stash", "-m", "wip"]))
                .expect("bare stash with joined -c and flag");
        assert_eq!(
            joined,
            os_vec(&["libra", "-ccore.a=1", "stash", "push", "-m", "wip"])
        );
    }

    #[test]
    fn cfg27_protected_override_error_maps_without_value_leak() {
        const CANARY: &str = "SECRET_CANARY_CLI_UNIT";
        for key in [
            "vault.env.foo",
            "vault.roottoken_enc",
            "vault.gpg.seckey_enc",
            "auth.token.example",
            "user.password",
            "core.askpass",
        ] {
            let arg = format!("{key}={CANARY}");
            let cli = Cli::try_parse_from(["libra", "-c", &arg, "status"])
                .expect("clap captures -c operand before protected-key validation");
            let err = crate::internal::config::CliConfigOverrides::parse_all(&cli.config_overrides)
                .expect_err("protected key must be rejected");
            let cli_err = CliError::command_usage(err.to_string())
                .with_stable_code(crate::utils::error::StableErrorCode::CliInvalidArguments);
            assert_eq!(cli_err.exit_code(), 129);
            assert_eq!(
                cli_err.stable_code(),
                crate::utils::error::StableErrorCode::CliInvalidArguments
            );
            assert!(
                !cli_err.message().contains(CANARY),
                "CLI error message must not leak value for {key}: {}",
                cli_err.message()
            );
        }

        let allowed = Cli::try_parse_from(["libra", "-c", "user.publickey=ssh-ed25519", "status"])
            .expect("user.publickey parses");
        let parsed =
            crate::internal::config::CliConfigOverrides::parse_all(&allowed.config_overrides)
                .expect("user.publickey exemption remains allowed");
        assert_eq!(
            parsed.get_last("user.publickey").map(|e| e.value.as_str()),
            Some("ssh-ed25519")
        );
    }

    // ─────────────────────────────────────────────────────────────────────────
    // Issue #557 Phase 2 (CO-16 / CO-31 / CO-13 / CO-20 / CO-14):
    // Pre-scan consumers, UI refusal, invocation scope, pre-lock workers, and
    // zero-persistent-open reserved-key rejection
    // ─────────────────────────────────────────────────────────────────────────

    #[test]
    fn cfg16_ui() {
        assert!(ui_window_launch(&os_vec(&["libra", "ui"])));
        assert!(ui_window_launch(&os_vec(&["libra", "--json", "ui"])));
        // Operand spelling `ui` must not trigger desktop UI launch.
        assert!(!ui_window_launch(&os_vec(&["libra", "-c", "ui", "status"])));
        assert!(!ui_window_launch(&os_vec(&["libra", "-cui", "status"])));
        assert!(!ui_window_launch(&os_vec(&[
            "libra",
            "-c",
            "core.a=ui",
            "status"
        ])));
        // Root `-c` with `ui` must never enter the GUI launch branch (CO-31).
        assert!(!ui_window_launch(&os_vec(&[
            "libra", "-c", "core.a=1", "ui"
        ])));
        assert!(!ui_window_launch(&os_vec(&["libra", "--", "ui"])));
    }

    #[test]
    fn cfg16_telemetry() {
        assert_eq!(
            canonical_command_name(Some(&["libra", "-c", "status", "log"])).as_deref(),
            Some("log")
        );
        assert_eq!(
            canonical_command_name(Some(&["libra", "-c", "status"])),
            None
        );
        assert_eq!(
            canonical_command_name(Some(&["libra", "-cstatus=1", "br"])).as_deref(),
            Some("branch")
        );
        assert_eq!(
            canonical_command_name(Some(&["libra", "-c", "core.a=1", "-ccore.b=2", "st"]))
                .as_deref(),
            Some("status")
        );
        assert_eq!(
            canonical_command_name(Some(&["libra", "-c", "core.a=1", "--", "status"])),
            None
        );
    }

    #[test]
    fn cfg16_classification() {
        // Declined interactive flag after root `-c` still resolves to real `add`.
        let add_argv = os_vec(&["libra", "-c", "core.a=1", "add", "-i"]);
        let add_err = Cli::try_parse_from(add_argv.clone()).expect_err("add -i rejected");
        let add_classified = classify_parse_error(&add_argv, &add_err);
        assert_eq!(
            add_classified.stable_code(),
            crate::utils::error::StableErrorCode::Unsupported
        );

        // `sparse-checkout` after root `-c` now parses as a supported top-level
        // command (`CSR2-01`), so missing subcommand yields a usage error rather
        // than `Unsupported`.
        let sc_argv = os_vec(&["libra", "-c", "core.a=1", "sparse-checkout"]);
        let sc_err = Cli::try_parse_from(sc_argv.clone()).expect_err("sparse-checkout missing sub");
        let sc_classified = classify_parse_error(&sc_argv, &sc_err);
        assert_eq!(
            sc_classified.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidArguments
        );

        // Operand spelling `sparse-checkout` must NOT confuse root `-c` parsing;
        // the real subcommand is `status`.
        let status_argv = os_vec(&["libra", "-c", "sparse-checkout", "status", "--bogus"]);
        let status_err = Cli::try_parse_from(status_argv.clone()).expect_err("status --bogus");
        let status_classified = classify_parse_error(&status_argv, &status_err);
        assert_eq!(
            status_classified.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidArguments
        );
        assert_eq!(status_classified.exit_code(), 129);

        // Unknown top-level command after root `-c` reports the real unknown command, not `-c` operand.
        let wat_argv = os_vec(&["libra", "-c", "status", "wat"]);
        let wat_err = Cli::try_parse_from(wat_argv.clone()).expect_err("unknown wat");
        let wat_classified = classify_parse_error(&wat_argv, &wat_err);
        assert_eq!(
            wat_classified.stable_code(),
            crate::utils::error::StableErrorCode::CliUnknownCommand
        );
        assert!(wat_classified.message().contains("'wat'"));
    }

    #[test]
    fn cfg16_separate_scan() {
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "core.a=1", "status"])),
            Some((3, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "--json", "status"])),
            Some((3, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "-c", "status"])),
            Some((3, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "--", "status"])),
            Some((3, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "status"])),
            None
        );
        assert_eq!(find_subcommand_index(&os_vec(&["libra", "-c"])), None);
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "status", "log"])),
            Some((3, false))
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8 = vec![
                std::ffi::OsString::from("libra"),
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from_vec(b"core.k=\xff".to_vec()),
                std::ffi::OsString::from("status"),
            ];
            assert_eq!(find_subcommand_index(&non_utf8), Some((3, false)));
        }
    }

    #[test]
    fn cfg16_joined_scan() {
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-ccore.a=1", "status"])),
            Some((2, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c--machine", "status"])),
            Some((2, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-cstatus", "log"])),
            Some((2, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-ccore.val=c", "status"])),
            Some((2, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-ccore.a=1"])),
            None
        );

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let non_utf8_joined = vec![
                std::ffi::OsString::from("libra"),
                std::ffi::OsString::from_vec(b"-ccore.k=\xff".to_vec()),
                std::ffi::OsString::from("status"),
            ];
            assert_eq!(find_subcommand_index(&non_utf8_joined), Some((2, false)));

            let non_utf8_clustered = vec![
                std::ffi::OsString::from("libra"),
                std::ffi::OsString::from_vec(b"-qccore.k=\xff".to_vec()),
                std::ffi::OsString::from("status"),
            ];
            assert_eq!(find_subcommand_index(&non_utf8_clustered), Some((2, false)));
        }
    }

    #[test]
    fn cfg16_repeated_scan() {
        assert_eq!(
            find_subcommand_index(&os_vec(&[
                "libra",
                "-c",
                "core.a=1",
                "-ccore.b=2",
                "-c",
                "core.c=-v",
                "status",
            ])),
            Some((6, false))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&[
                "libra", "-qc", "core.a=1", "-c", "core.b=2", "log",
            ])),
            Some((5, false))
        );
    }

    #[test]
    fn cfg16_separator_scan() {
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "core.a=1", "--", "status"])),
            Some((4, true))
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "-c", "core.a=1", "--"])),
            None
        );
        assert_eq!(
            find_subcommand_index(&os_vec(&["libra", "--", "-c", "core.a=1", "status"])),
            Some((2, true))
        );
    }

    #[tokio::test]
    async fn cfg31_library_ui_rejected() {
        const SENTINEL: &str = "UI_LIB_SENTINEL_31";
        let override_arg = format!("user.name={SENTINEL}");
        let err = parse_async(Some(&["libra", "-c", &override_arg, "ui"]))
            .await
            .expect_err("library dispatcher must reject `-c ... ui`");
        assert_eq!(err.exit_code(), 129);
        assert_eq!(
            err.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidArguments
        );
        assert!(
            !err.message().contains(SENTINEL),
            "UI rejection must not echo override value: {}",
            err.message()
        );

        // Joined `-c` with `ui` is rejected identically.
        let joined_arg = format!("-cuser.name={SENTINEL}");
        let joined_err = parse_async(Some(&["libra", &joined_arg, "ui"]))
            .await
            .expect_err("library dispatcher must reject joined `-c... ui`");
        assert_eq!(joined_err.exit_code(), 129);
        assert_eq!(
            joined_err.stable_code(),
            crate::utils::error::StableErrorCode::CliInvalidArguments
        );
        assert!(!joined_err.message().contains(SENTINEL));

        // Without `-c`, library dispatcher keeps its existing `LBR-UNSUPPORTED-001` refusal.
        let baseline_err = parse_async(Some(&["libra", "ui"]))
            .await
            .expect_err("library dispatcher cannot open desktop window");
        assert_eq!(
            baseline_err.stable_code(),
            crate::utils::error::StableErrorCode::Unsupported
        );
    }

    #[tokio::test]
    async fn cfg13_early_capture() {
        let overrides = std::sync::Arc::new(
            crate::internal::config::CliConfigOverrides::parse_all(["custom.capture13=leaked"])
                .expect("parse"),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

        let b_holder = std::sync::Arc::clone(&barrier);
        let holder = tokio::spawn(crate::internal::config::with_cli_config_overrides(
            overrides,
            async move {
                let _lock = CLI_INVOCATION_LOCK.lock().await;
                assert_eq!(
                    crate::internal::config::current_cli_config_override_last("custom.capture13")
                        .map(|e| e.value)
                        .as_deref(),
                    Some("leaked")
                );
                // Even an explicitly shielded nested call sees None.
                let nested_none =
                    crate::internal::config::with_cli_config_override_lease(None, async {
                        crate::internal::config::current_cli_config_overrides().is_none()
                    })
                    .await;
                assert!(nested_none);
                b_holder.wait().await;
                b_holder.wait().await;
            },
        ));

        barrier.wait().await;
        // Pre-lock capture recovery worker must run BEFORE `CLI_INVOCATION_LOCK` and
        // must not see the active CLI override.
        assert!(crate::internal::config::current_cli_config_overrides().is_none());
        let worker_err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            parse_async(Some(&[
                "libra",
                crate::internal::ai::capture::worker::WORKER_ARG,
                "unexpected-arg",
            ])),
        )
        .await
        .expect("pre-lock capture worker must not block on CLI_INVOCATION_LOCK")
        .expect_err("capture worker rejects unexpected args");
        assert!(
            worker_err
                .message()
                .contains("capture recovery worker does not accept arguments")
        );
        assert!(crate::internal::config::current_cli_config_overrides().is_none());

        barrier.wait().await;
        holder.await.expect("holder join");
    }

    #[tokio::test]
    async fn cfg13_return_cleanup() {
        let res = parse_async(Some(&[
            "libra",
            "-c",
            "custom.ret13=ephemeral",
            "config",
            "path",
            "--global",
        ]))
        .await;
        assert!(res.is_ok(), "normal command with -c failed: {res:?}");
        assert!(crate::internal::config::current_cli_config_overrides().is_none());
        assert!(
            crate::internal::config::current_cli_config_override_last("custom.ret13").is_none()
        );
        let follow_up = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::None,
            "custom.ret13",
        )
        .await
        .expect("follow-up strict read");
        assert_eq!(follow_up, None);
    }

    #[tokio::test]
    async fn cfg13_error_cleanup() {
        let err = parse_async(Some(&[
            "libra",
            "-c",
            "custom.err13=ephemeral",
            "config",
            "get",
            "--global",
            "custom.definitely-missing-key-557",
        ]))
        .await
        .expect_err("missing config key must fail");
        assert_ne!(err.exit_code(), 0);
        assert!(crate::internal::config::current_cli_config_overrides().is_none());
        assert!(
            crate::internal::config::current_cli_config_override_last("custom.err13").is_none()
        );
        let follow_up = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::None,
            "custom.err13",
        )
        .await
        .expect("follow-up strict read after error");
        assert_eq!(follow_up, None);
    }

    #[tokio::test]
    async fn cfg13_help_cleanup() {
        for argv in [
            &["libra", "-c", "custom.help13=ephemeral", "status", "--help"][..],
            &["libra", "-c", "custom.help13=ephemeral", "--help"][..],
        ] {
            let res = parse_async(Some(argv)).await;
            assert!(res.is_ok(), "help early return must succeed: {res:?}");
            assert!(crate::internal::config::current_cli_config_overrides().is_none());
            assert!(
                crate::internal::config::current_cli_config_override_last("custom.help13")
                    .is_none()
            );
        }
        let follow_up = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::None,
            "custom.help13",
        )
        .await
        .expect("follow-up strict read after help");
        assert_eq!(follow_up, None);
    }

    #[tokio::test]
    async fn cfg20_upgrade_worker() {
        let overrides = std::sync::Arc::new(
            crate::internal::config::CliConfigOverrides::parse_all(["custom.upg20=leaked"])
                .expect("parse"),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

        let b_holder = std::sync::Arc::clone(&barrier);
        let holder = tokio::spawn(crate::internal::config::with_cli_config_overrides(
            overrides,
            async move {
                let _lock = CLI_INVOCATION_LOCK.lock().await;
                assert_eq!(
                    crate::internal::config::current_cli_config_override_last("custom.upg20")
                        .map(|e| e.value)
                        .as_deref(),
                    Some("leaked")
                );
                let shielded =
                    crate::internal::config::with_cli_config_override_lease_sync(None, || {
                        crate::internal::config::current_cli_config_overrides().is_none()
                    });
                assert!(shielded);
                b_holder.wait().await;
                b_holder.wait().await;
            },
        ));

        barrier.wait().await;
        // Pre-lock upgrade probe runs BEFORE `CLI_INVOCATION_LOCK` and sees no overrides.
        assert!(crate::internal::config::current_cli_config_overrides().is_none());
        let probe_res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            parse_async(Some(&["libra", "__upgrade-probe", "--bogus"])),
        )
        .await
        .expect("pre-lock upgrade probe must not block on CLI_INVOCATION_LOCK");
        assert!(probe_res.is_err(), "malformed probe must fail closed");
        assert!(crate::internal::config::current_cli_config_overrides().is_none());

        barrier.wait().await;
        holder.await.expect("holder join");
    }

    #[tokio::test]
    async fn cfg20_mcp_worker() {
        let overrides = std::sync::Arc::new(
            crate::internal::config::CliConfigOverrides::parse_all(["custom.mcp20=leaked"])
                .expect("parse"),
        );
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));

        let b_holder = std::sync::Arc::clone(&barrier);
        let holder = tokio::spawn(crate::internal::config::with_cli_config_overrides(
            overrides,
            async move {
                let _lock = CLI_INVOCATION_LOCK.lock().await;
                assert_eq!(
                    crate::internal::config::current_cli_config_override_last("custom.mcp20")
                        .map(|e| e.value)
                        .as_deref(),
                    Some("leaked")
                );
                // Even if invoked on the same task, `with_cli_config_override_lease(None, ...)`
                // shields the pre-lock MCP read worker from outer overrides.
                let shielded =
                    crate::internal::config::with_cli_config_override_lease(None, async {
                        crate::internal::config::current_cli_config_overrides().is_none()
                    })
                    .await;
                assert!(shielded);
                b_holder.wait().await;
                b_holder.wait().await;
            },
        ));

        barrier.wait().await;
        let mcp_argv = os_vec(&["libra", "agent", "mcp", "--read-worker"]);
        assert!(
            crate::internal::ai::mcp_server::exec::is_read_worker_argv(&mcp_argv),
            "MCP read worker argv must hit pre-lock branch"
        );
        assert!(crate::internal::config::current_cli_config_overrides().is_none());
        assert!(
            crate::internal::config::current_cli_config_override_last("custom.mcp20").is_none()
        );

        barrier.wait().await;
        holder.await.expect("holder join");
    }

    #[tokio::test]
    async fn cfg14_no_persistent_open() {
        const CANARY: &str = "CANARY_NO_OPEN_14";

        // 1. Task-local persistent-config-open observer proves ZERO persistent config
        // DB opens occur across the reserved namespaces (`include.path` and
        // `includeIf.*` are now evaluated per `GIC-02`), including an alias-like
        // command name and a nonexistent `-C` directory.
        for (key, extra_args) in [
            ("core.objectformat", &["status"][..]),
            ("upgrade.mode", &["status"][..]),
            ("auth.token.github", &["auth", "status"][..]),
        ] {
            let override_arg = format!("{key}={CANARY}");
            let mut argv_owned: Vec<String> = vec![
                "libra".to_string(),
                "-C".to_string(),
                "/nonexistent/libra-557-must-not-open".to_string(),
                "-c".to_string(),
                override_arg,
            ];
            argv_owned.extend(extra_args.iter().map(|s| (*s).to_string()));
            let argv_refs: Vec<&str> = argv_owned.iter().map(String::as_str).collect();

            let (result, opens) = crate::internal::config::with_persistent_config_open_observer(
                parse_async(Some(&argv_refs)),
            )
            .await;
            let err = result.expect_err(&format!("reserved key {key} must be rejected"));
            assert_eq!(err.exit_code(), 129, "key={key}");
            assert_eq!(
                err.stable_code(),
                crate::utils::error::StableErrorCode::CliInvalidArguments,
                "key={key}"
            );
            assert!(
                !err.message().contains(CANARY),
                "rejection must not echo value for {key}: {}",
                err.message()
            );
            assert_eq!(
                opens, 0,
                "reserved key {key} must reject BEFORE opening any persistent config store"
            );
        }

        // 2. Kernel-level observable file-open trap (Unix FIFO with no writer):
        // opening the FIFO for read would block until timeout; rejection before
        // any file open completes immediately with 0 persistent opens.
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let fifo_path = tmp.path().join("must-not-open.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("create fifo");
            assert!(status.success(), "mkfifo failed");
            let fifo_str = fifo_path.to_str().expect("utf8 fifo path");

            let (result, opens) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::internal::config::with_persistent_config_open_observer(parse_async(Some(
                    &[
                        "libra",
                        "-c",
                        "core.objectformat=sha256",
                        "config",
                        "--file",
                        fifo_str,
                        "get",
                        "core.bare",
                    ],
                ))),
            )
            .await
            .expect("reserved key rejection must NOT open --file FIFO");
            let err = result.expect_err("core.objectformat must fail closed");
            assert_eq!(err.exit_code(), 129);
            assert_eq!(
                err.stable_code(),
                crate::utils::error::StableErrorCode::CliInvalidArguments
            );
            assert_eq!(opens, 0);
        }
    }

    fn project_archive_for_test(args: &[&str]) -> command::archive::argv::ArchiveArgvProjection {
        let raw: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
        let sub = find_subcommand_index(&raw);
        command::archive::argv::project_archive_argv(raw, sub)
    }

    #[test]
    fn ar03_argv_projection_order() {
        use command::archive::argv::ArchiveOrderedEvent;
        let proj = project_archive_for_test(&[
            "libra",
            "archive",
            "--prefix=one/",
            "--add-file=untracked",
            "--prefix=two/",
            "--add-file=dir/untracked",
            "--prefix=",
            "HEAD",
        ]);
        assert!(proj.is_archive);
        assert_eq!(
            proj.events,
            vec![
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("one/")),
                ArchiveOrderedEvent::AddFile {
                    path: std::ffi::OsString::from("untracked"),
                    prefix: Some(std::ffi::OsString::from("one/")),
                },
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("two/")),
                ArchiveOrderedEvent::AddFile {
                    path: std::ffi::OsString::from("dir/untracked"),
                    prefix: Some(std::ffi::OsString::from("two/")),
                },
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("")),
            ]
        );
        assert_eq!(proj.final_tree_prefix, None);
    }

    #[test]
    fn ar03_argv_projection_separate_values() {
        use command::archive::argv::ArchiveOrderedEvent;
        let proj = project_archive_for_test(&[
            "libra",
            "archive",
            "--prefix",
            "one/",
            "--add-file",
            "untracked",
            "--prefix",
            "two/",
            "--add-virtual-file",
            "hello:world",
            "--prefix",
            "",
            "HEAD",
        ]);
        assert!(proj.is_archive);
        assert_eq!(
            proj.events,
            vec![
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("one/")),
                ArchiveOrderedEvent::AddFile {
                    path: std::ffi::OsString::from("untracked"),
                    prefix: Some(std::ffi::OsString::from("one/")),
                },
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("two/")),
                ArchiveOrderedEvent::AddVirtualFile {
                    spec: std::ffi::OsString::from("hello:world"),
                    prefix: Some(std::ffi::OsString::from("two/")),
                },
                ArchiveOrderedEvent::Prefix(std::ffi::OsString::from("")),
            ]
        );
        assert_eq!(proj.final_tree_prefix, None);
        // Verify clap accepts the projected argv with separated values cleanly.
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should accept projected argv");
        assert!(matches!(parsed.command, Commands::Archive(_)));
    }

    #[test]
    fn ar18_cli_end_of_options_stops_numeric_rewrite() {
        let proj = project_archive_for_test(&[
            "libra",
            "archive",
            "--format=zip",
            "HEAD",
            "--end-of-options",
            "-0",
        ]);
        assert!(proj.is_archive);
        assert!(proj.saw_end_of_options);
        assert_eq!(proj.compression_level, None);
        assert!(!proj.has_compression_level_flag);
        assert_eq!(
            proj.post_terminator_positionals,
            vec![std::ffi::OsString::from("-0")]
        );
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should parse post-marker -0");
        match parsed.command {
            Commands::Archive(a) => {
                assert_eq!(a.compression_level, None);
                assert_eq!(a.treeish, Some(std::ffi::OsString::from("HEAD")));
                assert_eq!(a.paths, vec![std::ffi::OsString::from("-0")]);
            }
            other => panic!("expected Archive, got {other:?}"),
        }
    }

    #[test]
    fn ar05_cli_zero_level() {
        let proj = project_archive_for_test(&["libra", "archive", "-0", "HEAD"]);
        assert!(proj.is_archive);
        assert_eq!(proj.compression_level, Some(0));
        assert!(proj.has_compression_level_flag);
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should parse -0");
        match parsed.command {
            Commands::Archive(a) => assert_eq!(a.compression_level, Some(0)),
            other => panic!("expected Archive, got {other:?}"),
        }
    }

    #[test]
    fn ar05_cli_nine_level() {
        let proj = project_archive_for_test(&["libra", "archive", "-9", "HEAD"]);
        assert!(proj.is_archive);
        assert_eq!(proj.compression_level, Some(9));
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should parse -9");
        match parsed.command {
            Commands::Archive(a) => assert_eq!(a.compression_level, Some(9)),
            other => panic!("expected Archive, got {other:?}"),
        }
    }

    #[test]
    fn ar05_cli_last_numeric_wins() {
        let proj = project_archive_for_test(&["libra", "archive", "-0", "-9", "-3", "HEAD"]);
        assert_eq!(proj.compression_level, Some(3));
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should parse repeated -N");
        match parsed.command {
            Commands::Archive(a) => assert_eq!(a.compression_level, Some(3)),
            other => panic!("expected Archive, got {other:?}"),
        }

        let mixed =
            project_archive_for_test(&["libra", "archive", "--compression-level=9", "-0", "HEAD"]);
        assert_eq!(mixed.compression_level, Some(0));
        let parsed_mixed = Cli::try_parse_from(&mixed.argv).expect("clap parses mixed levels");
        match parsed_mixed.command {
            Commands::Archive(a) => assert_eq!(a.compression_level, Some(0)),
            other => panic!("expected Archive, got {other:?}"),
        }
    }

    #[test]
    fn ar05_cli_double_dash_stops_numeric_rewrite() {
        let proj =
            project_archive_for_test(&["libra", "archive", "--format=zip", "HEAD", "--", "-0"]);
        assert!(proj.is_archive);
        assert!(!proj.saw_end_of_options);
        assert_eq!(proj.compression_level, None);
        assert!(!proj.has_compression_level_flag);
        assert_eq!(
            proj.post_terminator_positionals,
            vec![std::ffi::OsString::from("-0")]
        );
        let parsed = Cli::try_parse_from(&proj.argv).expect("clap should parse post-dash -0");
        match parsed.command {
            Commands::Archive(a) => {
                assert_eq!(a.compression_level, None);
                assert_eq!(a.treeish, Some(std::ffi::OsString::from("HEAD")));
                assert_eq!(a.paths, vec![std::ffi::OsString::from("-0")]);
            }
            other => panic!("expected Archive, got {other:?}"),
        }
    }

    #[test]
    fn pl04_rewrite_short_r_value() {
        assert_eq!(
            rewrite_pull_args(os_vec(&["libra", "pull", "-ri", ".", "side"])),
            os_vec(&["libra", "pull", "--rebase=i", ".", "side"])
        );
    }

    #[test]
    fn pl04_rewrite_bundle_q_then_r() {
        assert_eq!(
            rewrite_pull_args(os_vec(&["libra", "pull", "-qri", ".", "side"])),
            os_vec(&["libra", "pull", "--quiet", "--rebase=i", ".", "side"])
        );
    }

    #[test]
    fn pl04_rewrite_stops_at_double_dash() {
        let input = os_vec(&["libra", "pull", ".", "side", "--", "-ri"]);
        assert_eq!(rewrite_pull_args(input.clone()), input);
    }

    #[test]
    fn pl04_rewrite_other_commands_untouched() {
        let input = os_vec(&["libra", "log", "-r1"]);
        assert_eq!(rewrite_pull_args(input.clone()), input);
    }

    #[test]
    fn pl07_rewrite_global_q_then_pull_v() {
        assert_eq!(
            rewrite_pull_args(os_vec(&["libra", "-q", "pull", "-v", "../parent"])),
            os_vec(&["libra", "pull", "--verbose", "../parent"])
        );
    }

    #[test]
    fn pl07_rewrite_qri() {
        assert_eq!(
            rewrite_pull_args(os_vec(&["libra", "pull", "-qri", ".", "side"])),
            os_vec(&["libra", "pull", "--quiet", "--rebase=i", ".", "side"])
        );
    }

    #[test]
    fn pl07_rewrite_after_double_dash_untouched() {
        let input = os_vec(&["libra", "pull", ".", "side", "--", "-v"]);
        assert_eq!(rewrite_pull_args(input.clone()), input);
    }

    #[test]
    fn pl07_rewrite_other_commands_untouched() {
        let input = os_vec(&["libra", "fetch", "-q", "-v", "origin"]);
        assert_eq!(rewrite_pull_args(input.clone()), input);
    }

    #[test]
    fn am08_resolve_quiet_cross_layer_and_machine() {
        let check = |raw: &[&str], expected_quiet: bool| {
            let argv = os_vec(raw);
            let parsed = Cli::try_parse_from(argv.clone()).expect("am argv must parse");
            let Commands::Am(ref am_args) = parsed.command else {
                panic!("expected Commands::Am for {raw:?}");
            };
            let actual =
                resolve_am_quiet_from_argv(parsed.quiet, parsed.machine, am_args.no_quiet, &argv)
                    .expect("resolve am quiet");
            assert_eq!(actual, expected_quiet, "argv={raw:?}");
        };
        check(&["libra", "-q", "am", "--no-quiet"], false);
        check(&["libra", "-C", "/tmp", "-q", "am", "--no-quiet"], false);
        check(&["libra", "am", "--quiet", "--no-quiet"], false);
        check(&["libra", "am", "--no-quiet", "--quiet"], true);
        check(&["libra", "am", "--no-quiet", "-q"], true);
        check(&["libra", "-q", "am", "--no-quiet", "-q"], true);
        check(
            &["libra", "-q", "am", "--no-quiet", "--quiet", "--no-quiet"],
            false,
        );
        check(&["libra", "--machine", "am", "--no-quiet"], true);
    }

    #[test]
    fn symbolic_ref_output_quiet_only_uses_root_option() {
        let check = |raw: &[&str], expected_quiet: bool| {
            let argv = os_vec(raw);
            let parsed = Cli::try_parse_from(argv.clone()).expect("symbolic-ref argv must parse");
            assert!(matches!(parsed.command, Commands::SymbolicRef(_)));
            let actual = resolve_symbolic_ref_output_quiet_from_argv(parsed.quiet, &argv)
                .expect("resolve symbolic-ref output quiet");
            assert_eq!(actual, expected_quiet, "argv={raw:?}");
        };
        check(&["libra", "symbolic-ref", "-q", "HEAD"], false);
        check(&["libra", "symbolic-ref", "--quiet", "HEAD"], false);
        check(&["libra", "--quiet", "symbolic-ref", "HEAD"], true);
        check(&["libra", "-q", "symbolic-ref", "-q", "HEAD"], true);
        check(&["libra", "-C", "/tmp", "-q", "symbolic-ref", "HEAD"], true);
        check(
            &["libra", "-c", "symbolic-ref=value", "symbolic-ref", "-q"],
            false,
        );
    }

    #[test]
    fn auto_maintenance_program_override_requires_libra_test_sentinel() {
        use std::ffi::OsStr;

        let current = std::env::current_exe().expect("current_exe");
        let custom = OsStr::new("/nonexistent/test-maintenance-program");

        assert_eq!(
            resolve_auto_maintenance_program_from(None, Some(custom)).expect("no sentinel"),
            current
        );
        assert_eq!(
            resolve_auto_maintenance_program_from(Some("0"), Some(custom)).expect("zero sentinel"),
            current
        );
        assert_eq!(
            resolve_auto_maintenance_program_from(Some("1"), Some(OsStr::new("")))
                .expect("empty override"),
            current
        );
        assert_eq!(
            resolve_auto_maintenance_program_from(Some("1"), Some(custom))
                .expect("active sentinel + override"),
            std::path::PathBuf::from(custom)
        );
    }

    #[test]
    fn auto_maintenance_command_args_forward_repo_context_and_keep_trace_argv_git_compatible() {
        let overrides = crate::internal::config::CliConfigOverrides::parse_all(&[
            "gc.auto=1".to_string(),
            "http.extraHeader=Authorization: Bearer super-secret-token".to_string(),
            "credential.helper=store".to_string(),
            "core.sshCommand=evil".to_string(),
            "maintenance.autoDetach=false".to_string(),
        ])
        .expect("parse overrides");
        let (args, git_args) = build_auto_maintenance_command_args(
            Some(Path::new("/repo/.libra")),
            Some(Path::new("/repo")),
            true,
            Some(&overrides),
            false,
            false,
        );
        assert!(
            args.iter().all(|a| {
                let s = a.to_string_lossy();
                !s.contains("super-secret-token")
                    && !s.contains("extraHeader")
                    && !s.contains("credential.helper")
                    && !s.contains("sshCommand")
            }),
            "auto-maintenance child argv must never expose non-allowlisted or sensitive -c values: {args:?}"
        );
        assert_eq!(
            git_args,
            ["maintenance", "run", "--auto", "--no-quiet", "--no-detach"]
        );
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            vec![
                "--git-dir",
                "/repo/.libra",
                "--work-tree",
                "/repo",
                "--bare",
                "-c",
                "gc.auto=1",
                "-c",
                "maintenance.autoDetach=false",
                "maintenance",
                "run",
                "--auto",
                "--no-quiet",
                "--no-detach",
            ]
        );
    }
}

/// CP-00 (plan-20260923) inventory helper: walk the compiled clap command
/// tree and emit a flat, exhaustive row per command node and per argument.
/// Output is TSV so a script can build the reviewed coverage ledger.
/// Columns: kind, command_path, arg_id, num_args, value_names, is_flag.
#[test]
fn cp00_dump_cli_tree_for_coverage_ledger() {
    use std::io::Write;

    use clap::{ArgAction, CommandFactory};

    fn walk(cmd: &clap::Command, prefix: &str, out: &mut String) {
        let path = if prefix.is_empty() {
            cmd.get_name().to_string()
        } else {
            format!("{prefix} {}", cmd.get_name())
        };
        out.push_str(&format!("node\t{path}\t-\t\t\t\n"));
        for arg in cmd.get_arguments() {
            let id = arg.get_id().to_string();
            let kind = match arg.get_action() {
                ArgAction::Set
                | ArgAction::SetTrue
                | ArgAction::Append
                | ArgAction::Count
                | ArgAction::SetFalse
                | ArgAction::Help
                | ArgAction::Version => "flag",
                _ => "arg",
            };
            let num = arg
                .get_num_args()
                .map(|n| n.to_string())
                .unwrap_or_default();
            let names = arg
                .get_value_names()
                .map(|v| v.join(","))
                .unwrap_or_default();
            out.push_str(&format!("arg\t{path}\t{id}\t{num}\t{names}\t{kind}\n"));
        }
        for sub in cmd.get_subcommands() {
            walk(sub, &path, out);
        }
    }

    let cli = <Cli as CommandFactory>::command();
    let mut out = String::new();
    for sub in cli.get_subcommands() {
        walk(sub, "", &mut out);
    }
    let mut stdout = std::io::stdout();
    stdout
        .write_all(out.as_bytes())
        .expect("write cli tree dump");
}
