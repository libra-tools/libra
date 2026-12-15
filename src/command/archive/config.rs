//! Read-only cascaded configuration and remote reachability checks for
//! `libra archive` (`DEFER-AR-11`, `DEFER-AR-14`, ADR-AR-05, ADR-AR-06).
//!
//! Configuration queries cascade system -> global -> repository-local -> CLI
//! `-c` overrides strictly read-only across SQLite and Redb, never creating a
//! repository, never running schema migrations, and never mutating global or
//! system configuration databases. Listing never executes filter commands.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
};

use git_internal::{
    hash::ObjectHash,
    internal::object::{
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};
use libra_core::internal::scoped_config::ConfigScope;

use crate::{
    command::load_object,
    internal::{
        config::{
            ConfigKeyIdentity, ConfigKvEntry, current_cli_config_overrides,
            global_config_resolution, parse_git_bool,
        },
        db::DatabaseRole,
        head::Head,
        object_format::parse_repo_oid,
    },
    storage::{
        RefTarget,
        config_store::{
            CONFIG_REDB_FILE_NAME, CONFIG_SQLITE_FILE_NAME, config_scope_dir_from_db_path,
            open_config_scope_read_only,
        },
        error::StorageBackendError,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        util,
    },
};

/// Built-in Git-compatible format list order (AR-09).
pub(crate) const BUILTIN_LIST_FORMATS: &[&str] = &["tar", "tgz", "tar.gz", "zip"];

/// Upper bound on total objects visited during `--remote` reachability walk
/// to bound memory and runtime against corrupt/adversarial object graphs.
const MAX_REACHABILITY_OBJECTS: usize = 2_000_000;

/// Configured custom `tar.<name>` archive filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TarFilterSpec {
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) remote_enabled: bool,
}

fn is_standard_config_scope_filename(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(CONFIG_SQLITE_FILE_NAME | CONFIG_REDB_FILE_NAME)
    )
}

fn is_system_config_disabled() -> bool {
    std::env::var("GIT_CONFIG_NOSYSTEM")
        .ok()
        .is_some_and(|raw| parse_git_bool(&raw).unwrap_or(false))
}

/// Read all config entries from a Global or System scope path strictly
/// read-only without creating files, directories, locks, or schema changes.
async fn read_scope_config_entries_read_only(
    db_path: &Path,
    role: DatabaseRole,
) -> CliResult<Vec<ConfigKvEntry>> {
    if is_standard_config_scope_filename(db_path) {
        let scope_dir = match config_scope_dir_from_db_path(db_path) {
            Ok(dir) => dir,
            Err(_) => return Ok(Vec::new()),
        };
        match open_config_scope_read_only(&scope_dir, role).await {
            Ok(store) => {
                let rows = match store.list_all().await {
                    Ok(rows) => rows,
                    Err(err) if role == DatabaseRole::SystemConfig => {
                        tracing::debug!(
                            path = %db_path.display(),
                            error = %err,
                            "skipping unreadable system config scope for archive"
                        );
                        return Ok(Vec::new());
                    }
                    Err(err) => {
                        return Err(CliError::fatal(format!(
                            "failed to read global config '{}': {err}",
                            db_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                };
                return Ok(rows
                    .into_iter()
                    .map(|row| ConfigKvEntry {
                        key: row.key,
                        value: row.value,
                        encrypted: row.encrypted,
                    })
                    .collect());
            }
            Err(StorageBackendError::NotFound { .. }) => return Ok(Vec::new()),
            Err(err) if role == DatabaseRole::SystemConfig => {
                tracing::debug!(
                    path = %db_path.display(),
                    error = %err,
                    "skipping unreadable system config scope for archive"
                );
                return Ok(Vec::new());
            }
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to open global config '{}' read-only: {err}",
                    db_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    // Custom non-standard filename (e.g. `LIBRA_CONFIG_GLOBAL_DB=/tmp/custom.db`
    // or `/tmp/custom.redb`): dispatch explicitly across both storage backends
    // strictly read-only.
    if !db_path.exists() {
        return Ok(Vec::new());
    }
    let backend = if db_path.extension().and_then(|ext| ext.to_str()) == Some("redb") {
        crate::storage::StorageBackendKind::Redb
    } else {
        crate::storage::StorageBackendKind::Sqlite
    };
    let opened: Result<Option<Box<dyn crate::storage::ConfigStore>>, StorageBackendError> =
        match backend {
            crate::storage::StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    crate::storage::RedbConfigStore::open_read_only(db_path, role)
                        .map(|store| Some(Box::new(store) as Box<dyn crate::storage::ConfigStore>))
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    Ok(None)
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    crate::storage::SqliteConfigStore::open_read_only(db_path, role)
                        .await
                        .map(|store| Some(Box::new(store) as Box<dyn crate::storage::ConfigStore>))
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    Ok(None)
                }
            }
        };
    match opened {
        Ok(Some(store)) => {
            let rows = match store.list_all().await {
                Ok(rows) => rows,
                Err(err) if role == DatabaseRole::SystemConfig => {
                    tracing::debug!(
                        path = %db_path.display(),
                        error = %err,
                        "skipping unreadable custom system config for archive"
                    );
                    return Ok(Vec::new());
                }
                Err(err) => {
                    return Err(CliError::fatal(format!(
                        "failed to read global config '{}': {err}",
                        db_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            };
            Ok(rows
                .into_iter()
                .map(|row| ConfigKvEntry {
                    key: row.key,
                    value: row.value,
                    encrypted: row.encrypted,
                })
                .collect())
        }
        Ok(None) => Ok(Vec::new()),
        Err(err) if role == DatabaseRole::SystemConfig => {
            tracing::debug!(
                path = %db_path.display(),
                error = %err,
                "skipping unreadable custom system config for archive"
            );
            Ok(Vec::new())
        }
        Err(err) => Err(CliError::fatal(format!(
            "failed to open global config '{}' read-only: {err}",
            db_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

/// Read cascaded config entries strictly read-only in Git precedence order:
/// system -> global -> repository-local (when `storage` is `Some`) -> CLI `-c`.
async fn read_cascaded_config_entries_read_only(
    storage: Option<&Path>,
) -> CliResult<Vec<ConfigKvEntry>> {
    let mut entries: Vec<ConfigKvEntry> = Vec::new();

    if !is_system_config_disabled()
        && let Some(system_path) = ConfigScope::System.get_config_path()
    {
        entries.extend(
            read_scope_config_entries_read_only(&system_path, DatabaseRole::SystemConfig).await?,
        );
    }

    if let Some(resolution) = global_config_resolution() {
        entries.extend(
            read_scope_config_entries_read_only(&resolution.path, DatabaseRole::GlobalConfig)
                .await?,
        );
    }

    if let Some(repo_storage) = storage {
        let store = crate::storage::runtime::open_repo_config_store_read_only(repo_storage)
            .await
            .map_err(|err| {
                CliError::fatal(format!("failed to open repository config read-only: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let rows = store.list_all().await.map_err(|err| {
            CliError::fatal(format!("failed to read repository config: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        entries.extend(rows.into_iter().map(|row| ConfigKvEntry {
            key: row.key,
            value: row.value,
            encrypted: row.encrypted,
        }));
    }

    append_in_memory_cli_overrides(&mut entries);
    Ok(entries)
}

fn append_in_memory_cli_overrides(entries: &mut Vec<ConfigKvEntry>) {
    if let Some(overrides) = current_cli_config_overrides() {
        for entry in overrides.entries() {
            entries.push(ConfigKvEntry {
                key: entry.identity.canonical_key(),
                value: entry.value.clone(),
                encrypted: false,
            });
        }
    }
}

struct TarFilterRecord {
    name: String,
    command: Option<String>,
    remote_enabled: bool,
}

/// Parse `tar.<name>.command` and `tar.<name>.remote` entries into validated
/// filter records. Validates every relevant entry fail-closed before returning,
/// preserves exact subsection case, lets later scopes override earlier scopes,
/// and NEVER executes commands.
fn parse_tar_filters(entries: &[ConfigKvEntry]) -> CliResult<Vec<TarFilterSpec>> {
    let mut records: Vec<TarFilterRecord> = Vec::new();
    let mut by_name: HashMap<String, usize> = HashMap::new();

    for entry in entries {
        let Ok(identity) = ConfigKeyIdentity::parse(&entry.key) else {
            continue;
        };
        if identity.section() != "tar" {
            continue;
        }
        let Some(subsection) = identity.subsection() else {
            continue;
        };

        match identity.variable() {
            "command" => {
                if entry.encrypted {
                    return Err(CliError::command_usage(format!(
                        "encrypted value is not supported for config key '{}'",
                        entry.key
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                if entry.value.trim().is_empty() {
                    return Err(CliError::command_usage(format!(
                        "missing value for config key '{}'",
                        entry.key
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                let idx = if let Some(&idx) = by_name.get(subsection) {
                    idx
                } else {
                    let idx = records.len();
                    by_name.insert(subsection.to_string(), idx);
                    records.push(TarFilterRecord {
                        name: subsection.to_string(),
                        command: None,
                        remote_enabled: false,
                    });
                    idx
                };
                records[idx].command = Some(entry.value.clone());
            }
            "remote" => {
                if entry.encrypted {
                    return Err(CliError::command_usage(format!(
                        "encrypted value is not supported for config key '{}'",
                        entry.key
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                let enabled = parse_git_bool(&entry.value).ok_or_else(|| {
                    CliError::command_usage(format!(
                        "invalid boolean value '{}' for config key '{}'",
                        entry.value, entry.key
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
                let idx = if let Some(&idx) = by_name.get(subsection) {
                    idx
                } else {
                    let idx = records.len();
                    by_name.insert(subsection.to_string(), idx);
                    records.push(TarFilterRecord {
                        name: subsection.to_string(),
                        command: None,
                        remote_enabled: false,
                    });
                    idx
                };
                records[idx].remote_enabled = enabled;
            }
            _ => {}
        }
    }

    Ok(records
        .into_iter()
        .filter_map(|record| {
            record.command.map(|command| TarFilterSpec {
                name: record.name,
                command,
                remote_enabled: record.remote_enabled,
            })
        })
        .collect())
}

fn project_tar_filters(entries: &[ConfigKvEntry], is_remote: bool) -> CliResult<Vec<String>> {
    let filters = parse_tar_filters(entries)?;
    let mut result: Vec<String> = BUILTIN_LIST_FORMATS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut seen: HashSet<String> = result.iter().cloned().collect();

    for filter in filters {
        if is_remote && !filter.remote_enabled {
            continue;
        }
        if seen.insert(filter.name.clone()) {
            result.push(filter.name);
        }
    }

    Ok(result)
}

/// Resolve the complete list of archive formats for `--list` / `--remote=. --list`.
///
/// Cascades system -> global -> repository-local (when inside a repo) -> CLI `-c`
/// strictly read-only across SQLite and Redb. Outside a repository:
/// - Local `--list` still cascades system/global/`-c` without creating any DB.
/// - `--remote=. --list` fails closed with `RepoNotFound`.
pub(crate) async fn list_archive_formats(is_remote: bool) -> CliResult<Vec<String>> {
    match util::try_get_storage_path(None) {
        Ok(storage) => {
            let entries = read_cascaded_config_entries_read_only(Some(&storage)).await?;
            project_tar_filters(&entries, is_remote)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if is_remote {
                return Err(CliError::repo_not_found());
            }
            let entries = read_cascaded_config_entries_read_only(None).await?;
            project_tar_filters(&entries, false)
        }
        Err(err) => Err(
            CliError::fatal(format!("failed to locate repository storage: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

/// Return all validated custom `tar.<name>` filters visible in the current
/// repository (cascaded system -> global -> local -> CLI `-c`, read-only).
pub(crate) async fn configured_tar_filters() -> CliResult<Vec<TarFilterSpec>> {
    let storage = match util::try_get_storage_path(None) {
        Ok(storage) => Some(storage),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(
                CliError::fatal(format!("failed to locate repository storage: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    };
    let entries = read_cascaded_config_entries_read_only(storage.as_deref()).await?;
    parse_tar_filters(&entries)
}

/// Look up `remote.<name>.url` from cascaded read-only configuration when inside
/// a repository (or from global/system/`-c` outside a repository).
pub(crate) async fn resolve_remote_url_from_config(remote_name: &str) -> CliResult<Option<String>> {
    let storage = util::try_get_storage_path(None).ok();
    let entries = read_cascaded_config_entries_read_only(storage.as_deref()).await?;
    let mut url: Option<String> = None;
    for entry in entries {
        let Ok(identity) = ConfigKeyIdentity::parse(&entry.key) else {
            continue;
        };
        if identity.section() == "remote"
            && identity.subsection() == Some(remote_name)
            && identity.variable() == "url"
            && !entry.encrypted
            && !entry.value.trim().is_empty()
        {
            url = Some(entry.value);
        }
    }
    Ok(url)
}

/// Read `uploadarchive.allowUnreachable` (case-insensitive) from cascaded
/// read-only configuration (`system -> global -> local -> -c`). Defaults to
/// `false` when unset, and fails closed on invalid boolean values.
pub(crate) async fn uploadarchive_allow_unreachable(storage: &Path) -> CliResult<bool> {
    let entries = read_cascaded_config_entries_read_only(Some(storage)).await?;
    let mut last_value: Option<(&str, &str)> = None;
    for entry in &entries {
        let Ok(identity) = ConfigKeyIdentity::parse(&entry.key) else {
            continue;
        };
        if identity.section() == "uploadarchive"
            && identity.subsection().is_none()
            && identity.variable() == "allowunreachable"
        {
            if entry.encrypted {
                return Err(CliError::command_usage(format!(
                    "encrypted value is not supported for config key '{}'",
                    entry.key
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            last_value = Some((entry.key.as_str(), entry.value.as_str()));
        }
    }
    match last_value {
        None => Ok(false),
        Some((key, raw)) => parse_git_bool(raw).ok_or_else(|| {
            CliError::command_usage(format!(
                "invalid boolean value '{raw}' for config key '{key}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        }),
    }
}

/// Enforce `uploadarchive.allowUnreachable` for `--remote=.` invocations
/// (ADR-AR-05, AR-10/AC9..AC11, Git `archive.c:496,763`).
///
/// `check_oid` and `check_type` are the concrete object being requested (for
/// `<rev>:<path>`, the resolved `<rev>` object; for direct OIDs/refs, the
/// resolved target object before peeling a commit to its tree).
pub(crate) async fn ensure_remote_target_reachable(
    raw_treeish: &str,
    check_oid: ObjectHash,
    check_type: ObjectType,
) -> CliResult<()> {
    let storage = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    if uploadarchive_allow_unreachable(&storage).await? {
        return Ok(());
    }

    let git_store = crate::storage::runtime::open_git_store_read_only(&storage)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to open repository refs read-only: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let refs = git_store.list_refs(None).await.map_err(|err| {
        CliError::fatal(format!("failed to enumerate repository refs: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let mut tip_oids: Vec<ObjectHash> = Vec::new();
    if let Some(head_oid) = Head::current_commit_result().await.map_err(|err| {
        CliError::fatal(format!("failed to read HEAD for reachability check: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        tip_oids.push(head_oid);
    }
    for record in refs {
        if let RefTarget::Direct(oid_str) = record.target
            && let Ok(oid) = parse_repo_oid(&oid_str)
        {
            tip_oids.push(oid);
        }
    }

    let mut commit_queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut visited_commits: HashSet<ObjectHash> = HashSet::new();
    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut visited_trees: HashSet<ObjectHash> = HashSet::new();
    let mut visited_total: usize = 0;

    for tip in tip_oids {
        if tip == check_oid {
            return Ok(());
        }
        let Ok(chain) = util::peel_chain_typed(tip, "ref tip") else {
            continue;
        };
        for oid in &chain {
            if *oid == check_oid {
                return Ok(());
            }
        }
        let Some(&end_oid) = chain.last() else {
            continue;
        };
        let Ok((_, end_type)) = util::peel_to_non_tag_typed(end_oid, "ref tip") else {
            continue;
        };
        match end_type {
            ObjectType::Commit if visited_commits.insert(end_oid) => {
                commit_queue.push_back(end_oid);
            }
            ObjectType::Tree if visited_trees.insert(end_oid) => {
                tree_queue.push_back(end_oid);
            }
            _ => {}
        }
    }

    while let Some(commit_oid) = commit_queue.pop_front() {
        if commit_oid == check_oid {
            return Ok(());
        }
        visited_total += 1;
        if visited_total > MAX_REACHABILITY_OBJECTS {
            return Err(CliError::fatal(
                "remote archive reachability check exceeded object traversal limit",
            )
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        let Ok(commit) = load_object::<Commit>(&commit_oid) else {
            continue;
        };
        if check_type == ObjectType::Tree {
            if commit.tree_id == check_oid {
                return Ok(());
            }
            if visited_trees.insert(commit.tree_id) {
                tree_queue.push_back(commit.tree_id);
            }
        }
        for parent in commit.parent_commit_ids {
            if parent == check_oid {
                return Ok(());
            }
            if visited_commits.insert(parent) {
                commit_queue.push_back(parent);
            }
        }
    }

    if check_type == ObjectType::Tree {
        while let Some(tree_oid) = tree_queue.pop_front() {
            if tree_oid == check_oid {
                return Ok(());
            }
            visited_total += 1;
            if visited_total > MAX_REACHABILITY_OBJECTS {
                return Err(CliError::fatal(
                    "remote archive reachability check exceeded object traversal limit",
                )
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
            let Ok(tree) = load_object::<Tree>(&tree_oid) else {
                continue;
            };
            for item in &tree.tree_items {
                if item.mode == TreeItemMode::Tree {
                    if item.id == check_oid {
                        return Ok(());
                    }
                    if visited_trees.insert(item.id) {
                        tree_queue.push_back(item.id);
                    }
                }
            }
        }
    }

    Err(CliError::fatal(format!(
        "remote archive refused: object '{raw_treeish}' is not reachable from any ref"
    ))
    .with_stable_code(StableErrorCode::CliInvalidTarget)
    .with_hint(
        "configure 'uploadarchive.allowUnreachable = true' to allow archiving unreachable objects with '--remote=.'",
    ))
}
