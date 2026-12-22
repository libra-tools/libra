//! Read-only configured remote and local-only refspec completion provider (CP-09).
//!
//! Reads configured remote names and `remotes.<group>` groups strictly read-only across
//! repository, worktree (when `extensions.worktreeConfig = true`), global, and system
//! configuration scopes without ever running legacy global-config migration, creating
//! directories/locks, contacting remote endpoints, or emitting credential-bearing URLs.

#[cfg(feature = "storage-redb")]
use std::ops::ControlFlow;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

#[cfg(feature = "storage-redb")]
use crate::storage::RedbConfigStore;
use crate::{
    internal::{
        completion::{
            context::{
                CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend,
                candidate_with_help, current_prefix, finalize_candidates, maybe_apply_test_delay,
                sqlite_has_table,
            },
            providers::refs::{
                RefCompletionMode, complete_refs, load_local_branches_and_tags,
                load_remote_tracking_branches_for_remote,
            },
        },
        config,
        db::schema::DatabaseRole,
    },
    storage::config_store::{
        ConfigScopeAuthority, LIBRA_CONFIG_SYSTEM_DB_ENV, config_scope_dir_from_db_path,
        default_system_config_db_path, inspect_config_scope_authority,
    },
};

/// Remote / refspec completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCompletionMode {
    /// Configured remote names (`push`, `fetch`, `pull`, `ls-remote`, `remote ...`, `agent push --remote`, etc.).
    RemoteName,
    /// Configured remote names plus `remotes.<group>` group names (`remote update`).
    RemoteUpdateTarget,
    /// `push <repository> <refspec>...` local refspec components (no network, no remote URLs).
    PushRefspec,
    /// `push --force-with-lease=<refname>[:<expect>]`.
    PushForceWithLease,
    /// `fetch` positional #2+: remote names when `-m`/`--multiple`, otherwise local fetch refspecs.
    FetchRefspec,
    /// `fetch --refmap=<refspec>`.
    FetchRefmap,
    /// `pull <repository> <refspec>` (local cached remote-tracking branches only).
    PullRefspec,
    /// `remote set-branches <name> <branch>...` or `remote set-head <name> <branch>`.
    RemoteBranchForNamedRemote,
    /// `ls-remote <repository> [patterns]...` (local cached remote-tracking refs only).
    LsRemotePattern,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for remote/refspec args.
pub fn complete_remotes(
    ctx: &CompletionContext,
    mode: RemoteCompletionMode,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };

    match mode {
        RemoteCompletionMode::RemoteName => complete_remote_names(ctx, prefix, false),
        RemoteCompletionMode::RemoteUpdateTarget => complete_remote_names(ctx, prefix, true),
        RemoteCompletionMode::PushRefspec => complete_push_refspec(ctx, prefix),
        RemoteCompletionMode::PushForceWithLease => complete_push_force_with_lease(ctx, prefix),
        RemoteCompletionMode::FetchRefspec => {
            if ctx.subcommand().has_arg("multiple") {
                complete_remote_names(ctx, prefix, false)
            } else {
                complete_fetch_refspec(ctx, prefix)
            }
        }
        RemoteCompletionMode::FetchRefmap => complete_fetch_refspec(ctx, prefix),
        RemoteCompletionMode::PullRefspec => complete_pull_refspec(ctx, prefix),
        RemoteCompletionMode::RemoteBranchForNamedRemote => {
            complete_remote_branch_for_named_remote(ctx, prefix)
        }
        RemoteCompletionMode::LsRemotePattern => complete_ls_remote_pattern(ctx, prefix),
    }
}

fn complete_remote_names(
    ctx: &CompletionContext,
    prefix: &str,
    include_groups: bool,
) -> Vec<CompletionCandidate> {
    let repo = ctx.discover_repo();
    let (remotes, groups) = ctx
        .block_on_bounded(async move {
            load_configured_remotes_and_groups(ctx, repo.as_ref(), prefix, include_groups).await
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(remotes.len() + groups.len());
    for name in remotes {
        // Never emit raw remote URLs (they may contain embedded credentials).
        out.push(candidate_with_help(name, Some("remote")));
    }
    if include_groups {
        for group in groups {
            out.push(candidate_with_help(group, Some("remote group")));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_push_refspec(ctx: &CompletionContext, prefix: &str) -> Vec<CompletionCandidate> {
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let remote = ctx.subcommand().positional(0).unwrap_or("origin");

    // Exclusion pattern: `^<pattern>`
    if let Some(rest) = prefix.strip_prefix('^') {
        let (branches, tags) = load_local_branches_and_tags(ctx, &repo, rest);
        let mut out = Vec::new();
        for b in branches {
            out.push(candidate_with_help(format!("^{b}"), Some("exclude branch")));
        }
        for t in tags {
            out.push(candidate_with_help(format!("^{t}"), Some("exclude tag")));
        }
        return finalize_candidates(out, prefix, false);
    }

    // Explicit `<src>:<dst>` or `:<dst>` (delete remote ref)
    if let Some((src, dst_prefix)) = prefix.split_once(':') {
        let want_heads = dst_prefix.starts_with("refs/heads/");
        let want_tags = dst_prefix.starts_with("refs/tags/");
        let short_dst = dst_prefix
            .strip_prefix("refs/heads/")
            .or_else(|| dst_prefix.strip_prefix("refs/tags/"))
            .unwrap_or(dst_prefix);

        let mut out = Vec::new();
        if !want_tags {
            let cached_remote =
                load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_dst);
            for b in cached_remote {
                let target = if want_heads {
                    format!("{src}:refs/heads/{b}")
                } else {
                    format!("{src}:{b}")
                };
                out.push(candidate_with_help(target, Some("remote target branch")));
            }
        }
        let (branches, tags) = load_local_branches_and_tags(ctx, &repo, short_dst);
        if !want_tags {
            for b in branches {
                let target = if want_heads {
                    format!("{src}:refs/heads/{b}")
                } else {
                    format!("{src}:{b}")
                };
                out.push(candidate_with_help(target, Some("target branch")));
            }
        }
        if !want_heads {
            for t in tags {
                let target = if want_tags {
                    format!("{src}:refs/tags/{t}")
                } else {
                    format!("{src}:{t}")
                };
                out.push(candidate_with_help(target, Some("target tag")));
            }
        }
        return finalize_candidates(out, prefix, false);
    }

    // Delete mode (`push --delete <remote> <dst>`): cached remote branches + local branches/tags.
    let is_delete = ctx.subcommand().has_arg("delete");
    let want_heads = prefix.starts_with("refs/heads/");
    let want_tags = prefix.starts_with("refs/tags/");
    let short_pfx = prefix
        .strip_prefix("refs/heads/")
        .or_else(|| prefix.strip_prefix("refs/tags/"))
        .unwrap_or(prefix);

    let mut out = Vec::new();
    if is_delete && !want_tags {
        for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_pfx) {
            let val = if want_heads {
                format!("refs/heads/{b}")
            } else {
                b
            };
            out.push(candidate_with_help(val, Some("remote branch")));
        }
    }

    // Push `<src>` accepts local branches and local tags only (NOT HEAD or remote-tracking refs).
    let (branches, tags) = load_local_branches_and_tags(ctx, &repo, short_pfx);
    if !want_tags {
        for b in branches {
            let val = if want_heads {
                format!("refs/heads/{b}")
            } else {
                b
            };
            out.push(candidate_with_help(val, Some("local branch")));
        }
    }
    if !want_heads {
        for t in tags {
            let val = if want_tags {
                format!("refs/tags/{t}")
            } else {
                t
            };
            out.push(candidate_with_help(val, Some("local tag")));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_push_force_with_lease(
    ctx: &CompletionContext,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    if let Some((refname, expect_pfx)) = prefix.split_once(':') {
        let expect_os = std::ffi::OsStr::new(expect_pfx);
        let cands = complete_refs(
            ctx,
            RefCompletionMode::AnyCommitishWithAutoMerge,
            0,
            expect_os,
        );
        let head = format!("{refname}:");
        return cands
            .into_iter()
            .map(|c| c.add_prefix(head.as_str()))
            .collect();
    }

    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let remote = ctx.subcommand().positional(0).unwrap_or("origin");
    let want_heads = prefix.starts_with("refs/heads/");
    let want_tags = prefix.starts_with("refs/tags/");
    let short_pfx = prefix
        .strip_prefix("refs/heads/")
        .or_else(|| prefix.strip_prefix("refs/tags/"))
        .unwrap_or(prefix);

    let (branches, tags) = load_local_branches_and_tags(ctx, &repo, short_pfx);
    let mut out = Vec::new();
    if !want_tags {
        for b in branches {
            let val = if want_heads {
                format!("refs/heads/{b}")
            } else {
                b
            };
            out.push(candidate_with_help(val, Some("branch")));
        }
        for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_pfx) {
            let val = if want_heads {
                format!("refs/heads/{b}")
            } else {
                b
            };
            out.push(candidate_with_help(val, Some("remote branch")));
        }
    }
    if !want_heads {
        for t in tags {
            let val = if want_tags {
                format!("refs/tags/{t}")
            } else {
                t
            };
            out.push(candidate_with_help(val, Some("tag")));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_fetch_refspec(ctx: &CompletionContext, prefix: &str) -> Vec<CompletionCandidate> {
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let remote = ctx.subcommand().positional(0).unwrap_or("origin");
    let (force_pfx, body) = match prefix.strip_prefix('+') {
        Some(rest) => ("+", rest),
        None => ("", prefix),
    };

    // `[+]<src>:<dst>` -> local destination ref.
    if let Some((src, dst_pfx)) = body.split_once(':') {
        let head = format!("{force_pfx}{src}:");
        let want_heads = dst_pfx.starts_with("refs/heads/");
        let want_remotes = dst_pfx.starts_with("refs/remotes/");
        let want_tags = dst_pfx.starts_with("refs/tags/");
        let mut out = Vec::new();

        if want_remotes {
            let rem_body = dst_pfx.strip_prefix("refs/remotes/").unwrap_or("");
            let sub_pfx = rem_body.strip_prefix(&format!("{remote}/")).unwrap_or("");
            for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, sub_pfx) {
                out.push(candidate_with_help(
                    format!("{head}refs/remotes/{remote}/{b}"),
                    Some("remote-tracking target"),
                ));
            }
            let (local_branches, _) = load_local_branches_and_tags(ctx, &repo, sub_pfx);
            for b in local_branches {
                out.push(candidate_with_help(
                    format!("{head}refs/remotes/{remote}/{b}"),
                    Some("remote-tracking target"),
                ));
            }
        } else if want_tags {
            let short = dst_pfx.strip_prefix("refs/tags/").unwrap_or("");
            let (_, tags) = load_local_branches_and_tags(ctx, &repo, short);
            for t in tags {
                out.push(candidate_with_help(
                    format!("{head}refs/tags/{t}"),
                    Some("local tag target"),
                ));
            }
        } else {
            let short = dst_pfx.strip_prefix("refs/heads/").unwrap_or(dst_pfx);
            let (branches, _) = load_local_branches_and_tags(ctx, &repo, short);
            for b in branches {
                let val = if want_heads {
                    format!("{head}refs/heads/{b}")
                } else {
                    format!("{head}{b}")
                };
                out.push(candidate_with_help(val, Some("local branch target")));
            }
        }
        return finalize_candidates(out, prefix, false);
    }

    // `[+]<src>` -> locally cached remote-tracking branch names + `HEAD` + local refs (no network!).
    let want_heads = body.starts_with("refs/heads/");
    let want_tags = body.starts_with("refs/tags/");
    let short_pfx = body
        .strip_prefix("refs/heads/")
        .or_else(|| body.strip_prefix("refs/tags/"))
        .unwrap_or(body);

    let mut out = Vec::new();
    if !want_heads && !want_tags && "HEAD".starts_with(body) {
        out.push(candidate_with_help(
            format!("{force_pfx}HEAD"),
            Some("remote HEAD"),
        ));
    }
    if !want_tags {
        for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_pfx) {
            let val = if want_heads {
                format!("{force_pfx}refs/heads/{b}")
            } else {
                format!("{force_pfx}{b}")
            };
            out.push(candidate_with_help(val, Some("cached remote branch")));
        }
    }
    if want_tags {
        let (_, tags) = load_local_branches_and_tags(ctx, &repo, short_pfx);
        for t in tags {
            out.push(candidate_with_help(
                format!("{force_pfx}refs/tags/{t}"),
                Some("tag"),
            ));
        }
    }
    finalize_candidates(out, prefix, false)
}

fn complete_pull_refspec(ctx: &CompletionContext, prefix: &str) -> Vec<CompletionCandidate> {
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let remote = ctx.subcommand().positional(0).unwrap_or("origin");
    let want_heads = prefix.starts_with("refs/heads/");
    let short_pfx = prefix.strip_prefix("refs/heads/").unwrap_or(prefix);

    let mut out = Vec::new();
    for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_pfx) {
        let val = if want_heads {
            format!("refs/heads/{b}")
        } else {
            b
        };
        out.push(candidate_with_help(val, Some("cached remote branch")));
    }
    finalize_candidates(out, prefix, false)
}

fn complete_remote_branch_for_named_remote(
    ctx: &CompletionContext,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let Some(remote) = ctx.subcommand().positional(0) else {
        return Vec::new();
    };
    let branches = load_remote_tracking_branches_for_remote(ctx, &repo, remote, prefix);
    let out = branches
        .into_iter()
        .map(|b| candidate_with_help(b, Some("cached remote branch")))
        .collect();
    finalize_candidates(out, prefix, false)
}

fn complete_ls_remote_pattern(ctx: &CompletionContext, prefix: &str) -> Vec<CompletionCandidate> {
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };
    let remote = ctx.subcommand().positional(0).unwrap_or("origin");
    let want_heads = prefix.starts_with("refs/heads/");
    let want_tags = prefix.starts_with("refs/tags/");
    let short_pfx = prefix
        .strip_prefix("refs/heads/")
        .or_else(|| prefix.strip_prefix("refs/tags/"))
        .unwrap_or(prefix);

    let mut out = Vec::new();
    if !want_tags {
        for b in load_remote_tracking_branches_for_remote(ctx, &repo, remote, short_pfx) {
            let val = if want_heads {
                format!("refs/heads/{b}")
            } else {
                b
            };
            out.push(candidate_with_help(val, Some("cached remote branch")));
        }
    }
    if want_tags {
        let (_, tags) = load_local_branches_and_tags(ctx, &repo, short_pfx);
        for t in tags {
            out.push(candidate_with_help(format!("refs/tags/{t}"), Some("tag")));
        }
    }
    finalize_candidates(out, prefix, false)
}

/// Collect configured remote names (from `remote.<name>.url`) and optional `remotes.<group>`
/// names across repository, worktree, global, and system scopes strictly read-only.
///
/// Never runs legacy global-config migration, never creates directories or lock files, and
/// never returns URL values.
struct RemoteCollector<'a> {
    prefix: &'a str,
    include_groups: bool,
    remotes: BTreeSet<String>,
    groups: BTreeSet<String>,
}

impl<'a> RemoteCollector<'a> {
    fn new(prefix: &'a str, include_groups: bool) -> Self {
        Self {
            prefix,
            include_groups,
            remotes: BTreeSet::new(),
            groups: BTreeSet::new(),
        }
    }

    fn insert_remote(&mut self, name: String) {
        insert_bounded_name(&mut self.remotes, name, self.prefix);
    }

    fn insert_group(&mut self, group: String) {
        insert_bounded_name(&mut self.groups, group, self.prefix);
    }
}

async fn load_configured_remotes_and_groups(
    ctx: &CompletionContext,
    repo: Option<&DiscoveredRepo>,
    prefix: &str,
    include_groups: bool,
) -> (Vec<String>, Vec<String>) {
    let mut out = RemoteCollector::new(prefix, include_groups);

    // 1. Repository local scope (+ worktree scope when `extensions.worktreeConfig` is enabled).
    if let Some(repo) = repo {
        let mut worktree_config_enabled = false;
        collect_repo_config_remotes(ctx, repo, &mut out, &mut worktree_config_enabled).await;

        if worktree_config_enabled && repo.is_linked_worktree() {
            let wt_scope_dir = repo.worktree_gitdir.join("config-worktree");
            collect_scope_dir_config_remotes(
                ctx,
                &wt_scope_dir,
                DatabaseRole::GlobalConfig,
                &mut out,
            )
            .await;
        }
    }

    // 2. Global scope (strictly read-only; NEVER triggers `global_migration`!).
    if !ctx.is_expired()
        && let Some(resolution) = config::global_config_resolution()
    {
        collect_config_path_remotes_readonly(
            ctx,
            &resolution.path,
            DatabaseRole::GlobalConfig,
            resolution.migration_pending,
            &mut out,
        )
        .await;
    }

    // 3. System scope (strictly read-only).
    if !ctx.is_expired() {
        let system_path = std::env::var_os(LIBRA_CONFIG_SYSTEM_DB_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_system_config_db_path);
        collect_config_path_remotes_readonly(
            ctx,
            &system_path,
            DatabaseRole::SystemConfig,
            false,
            &mut out,
        )
        .await;
    }

    (
        out.remotes.into_iter().collect(),
        out.groups.into_iter().collect(),
    )
}

fn insert_bounded_name(set: &mut BTreeSet<String>, name: String, prefix: &str) {
    if !name.starts_with(prefix) {
        return;
    }
    set.insert(name);
    if set.len() > MAX_CANDIDATES {
        let _ = set.pop_last();
    }
}

async fn collect_repo_config_remotes(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    out: &mut RemoteCollector<'_>,
    worktree_config_enabled: &mut bool,
) {
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let Some(conn) = ctx
                .open_sqlite_readonly_checked(db_path, DatabaseRole::Repository)
                .await
            else {
                return;
            };
            collect_sqlite_config_remotes(&conn, out).await;
            if sqlite_has_table(&conn, "config_kv").await
                && let Ok(Some(row)) = conn
                    .query_one_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        "SELECT value FROM config_kv WHERE lower(key) = 'extensions.worktreeconfig' ORDER BY id DESC LIMIT 1",
                        [],
                    ))
                    .await
                && let Ok(val) = row.try_get_by_index::<String>(0)
            {
                *worktree_config_enabled = is_config_bool_true(&val);
            }
            let _ = conn.close().await;
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let Some(store) = ctx.open_redb_config_store(repo) else {
                return;
            };
            collect_config_store_remotes(ctx, &store, out);
            if let Ok(Some(entry)) = store.get_sync("extensions.worktreeConfig") {
                *worktree_config_enabled = is_config_bool_true(&entry.value);
            } else if let Ok(Some(entry)) = store.get_sync("extensions.worktreeconfig") {
                *worktree_config_enabled = is_config_bool_true(&entry.value);
            }
        }
    }
}

async fn collect_config_db_remotes_for_backend(
    ctx: &CompletionContext,
    backend: crate::storage::StorageBackendKind,
    db_path: &Path,
    role: DatabaseRole,
    out: &mut RemoteCollector<'_>,
) {
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                if std::fs::metadata(db_path).is_ok_and(|m| m.is_file())
                    && let Ok(store) = RedbConfigStore::open_read_only(db_path, role)
                {
                    collect_config_store_remotes(ctx, &store, out);
                }
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (ctx, db_path, role, out);
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            if let Some(conn) = ctx.open_sqlite_readonly_checked(db_path, role).await {
                collect_sqlite_config_remotes(&conn, out).await;
                let _ = conn.close().await;
            }
        }
    }
}

async fn collect_config_path_remotes_readonly(
    ctx: &CompletionContext,
    db_path: &Path,
    role: DatabaseRole,
    legacy_sqlite_only: bool,
    out: &mut RemoteCollector<'_>,
) {
    if legacy_sqlite_only {
        // Legacy `~/.libra/config.db`: open strictly read-only in place without touching
        // `~/.config/libra` or taking any migration lock.
        collect_config_db_remotes_for_backend(
            ctx,
            crate::storage::StorageBackendKind::Sqlite,
            db_path,
            role,
            out,
        )
        .await;
        return;
    }

    let Ok(scope_dir) = config_scope_dir_from_db_path(db_path) else {
        return;
    };
    if !scope_dir.is_dir() {
        return;
    }
    collect_scope_dir_config_remotes(ctx, &scope_dir, role, out).await;
}

async fn collect_scope_dir_config_remotes(
    ctx: &CompletionContext,
    scope_dir: &Path,
    role: DatabaseRole,
    out: &mut RemoteCollector<'_>,
) {
    if !scope_dir.is_dir() {
        return;
    }
    match inspect_config_scope_authority(scope_dir, role) {
        Ok(ConfigScopeAuthority::Manifest { manifest, db_path }) => {
            collect_config_db_remotes_for_backend(ctx, manifest.backend, &db_path, role, out).await;
        }
        Ok(ConfigScopeAuthority::LegacySqlite { db_path }) => {
            collect_config_db_remotes_for_backend(
                ctx,
                crate::storage::StorageBackendKind::Sqlite,
                &db_path,
                role,
                out,
            )
            .await;
        }
        Ok(ConfigScopeAuthority::UnmanifestedRedb { .. } | ConfigScopeAuthority::Empty)
        | Err(_) => {}
    }
}

async fn collect_sqlite_config_remotes(conn: &DatabaseConnection, out: &mut RemoteCollector<'_>) {
    let prefix = out.prefix;
    let limit = MAX_CANDIDATES as i64;
    if sqlite_has_table(conn, "config_kv").await {
        let remote_key_pfx = format!("remote.{prefix}");
        let remote_key_pfx_len = remote_key_pfx.chars().count() as i64;
        if let Ok(rows) = conn
            .query_all_raw(Statement::from_sql_and_values(
                conn.get_database_backend(),
                "SELECT DISTINCT key FROM config_kv \
                 WHERE substr(key, 1, ?) = ? \
                   AND length(key) > 11 \
                   AND lower(substr(key, -4)) = '.url' \
                 ORDER BY substr(key, 8, length(key) - 11) ASC LIMIT ?",
                [
                    remote_key_pfx_len.into(),
                    remote_key_pfx.into(),
                    limit.into(),
                ],
            ))
            .await
        {
            for row in rows {
                if let Ok(key) = row.try_get_by_index::<String>(0)
                    && let Some(name) = extract_remote_name_from_key(&key)
                {
                    out.insert_remote(name);
                }
            }
        }
        if out.include_groups {
            let group_key_pfx = format!("remotes.{prefix}");
            let group_key_pfx_len = group_key_pfx.chars().count() as i64;
            if let Ok(rows) = conn
                .query_all_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    "SELECT DISTINCT key FROM config_kv \
                     WHERE substr(key, 1, ?) = ? AND instr(substr(key, 9), '.') = 0 \
                     ORDER BY key ASC LIMIT ?",
                    [group_key_pfx_len.into(), group_key_pfx.into(), limit.into()],
                ))
                .await
            {
                for row in rows {
                    if let Ok(key) = row.try_get_by_index::<String>(0)
                        && let Some(group) = extract_remote_group_from_key(&key)
                    {
                        out.insert_group(group);
                    }
                }
            }
        }
    }

    // Legacy `config` table fallback (e.g., pre-config_kv legacy global `~/.libra/config.db`).
    if sqlite_has_table(conn, "config").await {
        let prefix_len = prefix.chars().count() as i64;
        let legacy_remote_stmt = if prefix.is_empty() {
            Statement::from_sql_and_values(
                conn.get_database_backend(),
                "SELECT DISTINCT name FROM config \
                 WHERE lower(configuration) = 'remote' AND lower(key) = 'url' \
                   AND name IS NOT NULL AND name <> '' \
                 ORDER BY name ASC LIMIT ?",
                [limit.into()],
            )
        } else {
            Statement::from_sql_and_values(
                conn.get_database_backend(),
                "SELECT DISTINCT name FROM config \
                 WHERE lower(configuration) = 'remote' AND lower(key) = 'url' \
                   AND name IS NOT NULL AND substr(name, 1, ?) = ? \
                 ORDER BY name ASC LIMIT ?",
                [prefix_len.into(), prefix.to_string().into(), limit.into()],
            )
        };
        if let Ok(rows) = conn.query_all_raw(legacy_remote_stmt).await {
            for row in rows {
                if let Ok(name) = row.try_get_by_index::<String>(0)
                    && !name.is_empty()
                {
                    out.insert_remote(name);
                }
            }
        }
        if out.include_groups {
            let legacy_group_stmt = if prefix.is_empty() {
                Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    "SELECT DISTINCT key FROM config \
                     WHERE lower(configuration) = 'remotes' AND key IS NOT NULL AND key <> '' \
                     ORDER BY key ASC LIMIT ?",
                    [limit.into()],
                )
            } else {
                Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    "SELECT DISTINCT key FROM config \
                     WHERE lower(configuration) = 'remotes' AND key IS NOT NULL \
                       AND substr(key, 1, ?) = ? \
                     ORDER BY key ASC LIMIT ?",
                    [prefix_len.into(), prefix.to_string().into(), limit.into()],
                )
            };
            if let Ok(rows) = conn.query_all_raw(legacy_group_stmt).await {
                for row in rows {
                    if let Ok(group) = row.try_get_by_index::<String>(0)
                        && !group.is_empty()
                    {
                        out.insert_group(group);
                    }
                }
            }
        }
    }
}

#[cfg(feature = "storage-redb")]
fn collect_config_store_remotes(
    ctx: &CompletionContext,
    store: &RedbConfigStore,
    out: &mut RemoteCollector<'_>,
) {
    let prefix = out.prefix;
    let deadline = ctx.effective_provider_deadline();
    let remote_key_pfx = format!("remote.{prefix}");
    let mut local_remotes = BTreeSet::new();
    let _ = store.scan_distinct_keys_by_prefix_sync(&remote_key_pfx, deadline, |key| {
        if let Some(name) = extract_remote_name_from_key(key)
            && name.starts_with(prefix)
        {
            local_remotes.insert(name);
            if local_remotes.len() >= MAX_CANDIDATES {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    for name in local_remotes {
        out.insert_remote(name);
    }

    if out.include_groups {
        let group_key_pfx = format!("remotes.{prefix}");
        let mut local_groups = BTreeSet::new();
        let _ = store.scan_distinct_keys_by_prefix_sync(&group_key_pfx, deadline, |key| {
            if let Some(group) = extract_remote_group_from_key(key)
                && group.starts_with(prefix)
            {
                local_groups.insert(group);
                if local_groups.len() >= MAX_CANDIDATES {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        });
        for group in local_groups {
            out.insert_group(group);
        }
    }
}

/// Extract `<name>` from `remote.<name>.url` (handling dotted remote names like
/// `remote.my.origin.url` where the final segment is `.url`).
fn extract_remote_name_from_key(key: &str) -> Option<String> {
    let rest = key.strip_prefix("remote.")?;
    let (name, leaf) = rest.rsplit_once('.')?;
    if !name.is_empty() && leaf.eq_ignore_ascii_case("url") {
        Some(name.to_string())
    } else {
        None
    }
}

/// Extract `<group>` from `remotes.<group>`.
fn extract_remote_group_from_key(key: &str) -> Option<String> {
    let group = key.strip_prefix("remotes.")?;
    if !group.is_empty() && !group.contains('.') {
        Some(group.to_string())
    } else {
        None
    }
}

fn is_config_bool_true(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_remote_name_handles_simple_and_dotted_names() {
        assert_eq!(
            extract_remote_name_from_key("remote.origin.url").as_deref(),
            Some("origin")
        );
        assert_eq!(
            extract_remote_name_from_key("remote.corp.github.url").as_deref(),
            Some("corp.github")
        );
        assert_eq!(extract_remote_name_from_key("remote.origin.fetch"), None);
        assert_eq!(extract_remote_name_from_key("remote.pushDefault"), None);
        assert_eq!(extract_remote_name_from_key("remote..url"), None);
    }

    #[test]
    fn extract_remote_group_reads_remotes_section() {
        assert_eq!(
            extract_remote_group_from_key("remotes.default").as_deref(),
            Some("default")
        );
        assert_eq!(extract_remote_group_from_key("remotes."), None);
        assert_eq!(extract_remote_group_from_key("remote.origin.url"), None);
    }
}
