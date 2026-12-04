//! Read-only repository-local configuration and remote reachability checks for
//! `libra archive` (ADR-AR-05, ADR-AR-06, AR-09, AR-10, AR-19).
//!
//! All configuration queries open ONLY the repository-local store strictly
//! read-only (via `open_repo_config_store_read_only`), never creating a
//! repository, never applying schema migrations, and never opening or
//! mutating global or system configuration databases. Filter command strings
//! are NEVER executed.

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

use crate::{
    command::load_object,
    internal::{
        config::{ConfigKeyIdentity, ConfigKvEntry, current_cli_config_overrides, parse_git_bool},
        head::Head,
        object_format::parse_repo_oid,
    },
    storage::RefTarget,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        util,
    },
};

/// Built-in Git-compatible format list order (AR-09).
pub(crate) const BUILTIN_LIST_FORMATS: &[&str] = &["tar", "tgz", "tar.gz", "zip"];

/// Upper bound on total objects visited during `--remote=.` reachability walk
/// to bound memory and runtime against corrupt/adversarial object graphs.
const MAX_REACHABILITY_OBJECTS: usize = 2_000_000;

/// Read repository-local config entries strictly read-only (SQLite or Redb),
/// followed by any in-memory CLI `-c` overrides. Never touches global or
/// system configuration databases.
async fn read_repo_local_config_entries(storage: &Path) -> CliResult<Vec<ConfigKvEntry>> {
    let store = crate::storage::runtime::open_repo_config_store_read_only(storage)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to open repository config read-only: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let rows = store.list_all().await.map_err(|err| {
        CliError::fatal(format!("failed to read repository config: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut entries: Vec<ConfigKvEntry> = rows
        .into_iter()
        .map(|row| ConfigKvEntry {
            key: row.key,
            value: row.value,
            encrypted: row.encrypted,
        })
        .collect();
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
    has_command: bool,
    remote_enabled: bool,
}

/// Parse `tar.<name>.command` and `tar.<name>.remote` entries into an ordered,
/// deduplicated format list. Validates every relevant entry fail-closed before
/// returning, preserves exact subsection case, and NEVER executes commands.
fn project_tar_filters(entries: &[ConfigKvEntry], is_remote: bool) -> CliResult<Vec<String>> {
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
                        has_command: false,
                        remote_enabled: false,
                    });
                    idx
                };
                records[idx].has_command = true;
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
                        has_command: false,
                        remote_enabled: false,
                    });
                    idx
                };
                records[idx].remote_enabled = enabled;
            }
            _ => {}
        }
    }

    let mut result: Vec<String> = BUILTIN_LIST_FORMATS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut seen: HashSet<String> = result.iter().cloned().collect();

    for record in records {
        if !record.has_command {
            continue;
        }
        if is_remote && !record.remote_enabled {
            continue;
        }
        if seen.insert(record.name.clone()) {
            result.push(record.name);
        }
    }

    Ok(result)
}

/// Resolve the complete list of archive formats for `--list` / `--remote=. --list`.
///
/// Outside a repository:
/// - Local `--list` returns only the built-in formats (`tar`, `tgz`, `tar.gz`,
///   `zip`) without creating a repository or touching any config DB.
/// - `--remote=. --list` fails closed with `RepoNotFound`.
///
/// Inside a repository:
/// - Reads ONLY the repository-local config strictly read-only. Any read error
///   or malformed `tar.<name>.{command,remote}` config fails closed before any
///   output is printed.
pub(crate) async fn list_archive_formats(is_remote: bool) -> CliResult<Vec<String>> {
    match util::try_get_storage_path(None) {
        Ok(storage) => {
            let entries = read_repo_local_config_entries(&storage).await?;
            project_tar_filters(&entries, is_remote)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if is_remote {
                return Err(CliError::repo_not_found());
            }
            let mut entries = Vec::new();
            append_in_memory_cli_overrides(&mut entries);
            project_tar_filters(&entries, false)
        }
        Err(err) => Err(
            CliError::fatal(format!("failed to locate repository storage: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

/// Read `uploadarchive.allowUnreachable` (case-insensitive) strictly from
/// repository-local configuration (+ in-memory CLI `-c` overrides). Defaults to
/// `false` when unset, and fails closed on invalid boolean values.
pub(crate) async fn uploadarchive_allow_unreachable(storage: &Path) -> CliResult<bool> {
    let entries = read_repo_local_config_entries(storage).await?;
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
