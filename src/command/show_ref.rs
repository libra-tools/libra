//! Implements `show-ref` to list all refs (branches, tags) with their object IDs.

use std::collections::{HashMap, HashSet};

use clap::Parser;
use serde::Serialize;

use crate::{
    command::{
        show_ref_check, show_ref_deref, show_ref_exclude_existing,
        show_ref_render::{ShowRefRenderOptions, render_show_ref_entries},
    },
    internal::{
        branch::{Branch, BranchStoreError},
        head::Head,
        tag::{self, ListTagError},
        worktree_scope::WorktreeScope,
    },
    storage::StorageBackendKind,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        util,
    },
};

/// `--help` examples shown in `libra show-ref --help` output.
///
/// `show-ref` lists local references with their object hashes. The
/// banner pins the all-refs default, `--heads` / `--tags` scope
/// filters, the `--head` opt-in for including HEAD, `-s` for hash-only
/// output, a Git-style path-segment pattern filter, and a JSON variant
/// for agents so users see all supported forms without reading the
/// design doc. Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
pub const SHOW_REF_EXAMPLES: &str = "\
EXAMPLES:
    libra show-ref                   List all local refs with their object hashes
    libra show-ref --heads           List only branches (refs/heads/)
    libra show-ref --branches        Alias for --heads
    libra show-ref --branches --no-branches
                                     Reset branch-only filtering back to the default branch+tag listing
    libra show-ref --tags            List only tags (refs/tags/)
    libra show-ref --head            Include HEAD in the output
    libra show-ref -s --heads        Print branch hashes only (one per line, scripting-friendly)
    libra show-ref --abbrev=12       Abbreviate object IDs to 12 hex digits
    libra show-ref --abbrev=12 --no-abbrev --heads
                                     Reset abbreviated display back to full object IDs
    libra show-ref -d --tags         Peel annotated tags and show refs/tags/<name>^{} lines
    libra show-ref --verify refs/heads/main
                                     Verify an exact refname and print it
    libra show-ref --exists refs/heads/main
                                     Check whether an exact refname exists
    libra show-ref --exclude-existing
                                     Filter stdin to refs that do not exist locally
    libra show-ref main              Filter refs ending in the path segment 'main'
    libra show-ref --json --heads    Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = SHOW_REF_EXAMPLES)]
pub struct ShowRefArgs {
    /// Show only branches (refs/heads/); --branches is a Git-compatible alias
    #[clap(long, visible_alias = "branches", overrides_with = "no_heads")]
    pub heads: bool,

    /// Reset --heads / --branches scope filtering
    #[clap(long = "no-branches", overrides_with = "heads")]
    pub no_heads: bool,

    /// Show only tags (refs/tags/)
    #[clap(long, overrides_with = "no_tags")]
    pub tags: bool,

    /// Reset --tags scope filtering
    #[clap(long = "no-tags", overrides_with = "tags")]
    pub no_tags: bool,

    /// Include HEAD in the output
    #[clap(long = "head", overrides_with = "no_head")]
    pub head: bool,

    /// Reset --head so HEAD is omitted unless another mode includes it
    #[clap(long = "no-head", overrides_with = "head")]
    pub no_head: bool,

    /// Only show the object hash, optionally shortened to N hex digits
    #[clap(
        short = 's',
        long = "hash",
        visible_alias = "no-hash",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "0"
    )]
    pub hash: Option<usize>,

    /// Abbreviate object IDs to N hex digits, or 7 when no value is supplied
    #[clap(
        long = "abbrev",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "7",
        overrides_with = "no_abbrev"
    )]
    pub abbrev: Option<usize>,

    /// Reset --abbrev so object IDs are displayed at full width
    #[clap(long = "no-abbrev", overrides_with = "abbrev")]
    pub no_abbrev: bool,

    #[cfg_attr(
        doc,
        doc = " Dereference annotated tags and include peeled refs/tags/`<name>`^{} entries"
    )]
    #[cfg_attr(
        not(doc),
        doc = " Dereference annotated tags and include peeled refs/tags/<name>^{} entries"
    )]
    #[clap(short = 'd', long = "dereference", overrides_with = "no_dereference")]
    pub dereference: bool,

    /// Reset --dereference so annotated tags are not peeled
    #[clap(long = "no-dereference", overrides_with = "dereference")]
    pub no_dereference: bool,

    /// Verify exact refnames instead of pattern filtering
    #[clap(long, conflicts_with = "exists", overrides_with = "no_verify")]
    pub verify: bool,

    /// Reset --verify and return to normal pattern filtering
    #[clap(long = "no-verify", overrides_with = "verify")]
    pub no_verify: bool,

    /// Check whether exactly one ref exists without printing it
    #[clap(long, conflicts_with = "verify", overrides_with = "no_exists")]
    pub exists: bool,

    /// Reset --exists and return to normal ref listing
    #[clap(long = "no-exists", overrides_with = "exists")]
    pub no_exists: bool,

    /// Filter stdin to refs that do not already exist locally
    #[clap(
        long = "exclude-existing",
        value_name = "PATTERN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        conflicts_with_all = ["verify", "exists"]
    )]
    pub exclude_existing: Option<String>,

    /// Filter refs by path-segment suffix pattern
    pub pattern: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ShowRefEntry {
    pub(crate) hash: String,
    pub(crate) refname: String,
}

pub async fn execute(args: ShowRefArgs) -> Result<(), String> {
    execute_safe(args, &OutputConfig::default())
        .await
        .map_err(|err| err.render())
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Lists all refs (branches, tags) with their object IDs.
pub async fn execute_safe(args: ShowRefArgs, output: &OutputConfig) -> CliResult<()> {
    if let Some(pattern) = args.exclude_existing.as_deref() {
        return show_ref_exclude_existing::execute(
            if pattern.is_empty() {
                None
            } else {
                Some(pattern)
            },
            output,
        )
        .await;
    }
    if args.exists {
        return show_ref_check::execute_exists(&args, output).await;
    }
    if args.verify {
        return show_ref_check::execute_verify(&args, output).await;
    }

    let entries = collect_show_ref_entries(&args).await?;
    render_show_ref_entries(
        &entries,
        ShowRefRenderOptions::from_args(args.hash, args.abbrev),
        output,
    )
}

fn show_ref_branch_store_error(context: &str, error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to {context}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to {context}: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

fn show_ref_tag_list_error(error: ListTagError) -> CliError {
    let stable_code = match error {
        ListTagError::Query(_) => StableErrorCode::IoReadFailed,
        ListTagError::MissingCommit { .. }
        | ListTagError::InvalidObjectHash { .. }
        | ListTagError::MissingName
        | ListTagError::LoadObject { .. } => StableErrorCode::RepoCorrupt,
    };

    CliError::fatal(format!("failed to list tags: {error}")).with_stable_code(stable_code)
}

async fn collect_show_ref_entries(args: &ShowRefArgs) -> CliResult<Vec<ShowRefEntry>> {
    let show_all = !args.heads && !args.tags;
    let show_heads = args.heads || !args.tags;
    let show_tags = args.tags || !args.heads;
    let mut entries = collect_raw_show_ref_entries_scoped(
        args.head,
        show_heads,
        show_tags,
        show_all,
        args.dereference,
    )
    .await?;
    if !args.pattern.is_empty() {
        entries.retain(|entry| {
            entry.refname == "HEAD"
                || args
                    .pattern
                    .iter()
                    .any(|p| show_ref_pattern_matches(&entry.refname, p))
        });
    }

    entries.sort_by(|a, b| show_ref_sort_key(&a.refname).cmp(&show_ref_sort_key(&b.refname)));

    if entries.is_empty() {
        return Err(CliError::failure("no matching refs found")
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    Ok(entries)
}

fn show_ref_sort_key(refname: &str) -> (&[u8], bool) {
    match refname.strip_suffix("^{}") {
        Some(base) => (base.as_bytes(), true),
        None => (refname.as_bytes(), false),
    }
}

pub(crate) async fn list_raw_tag_refs_for_show_ref()
-> CliResult<Vec<(String, git_internal::hash::ObjectHash)>> {
    let backend = crate::storage::runtime::detect_current_repo_backend().map_err(|err| {
        CliError::fatal(format!("failed to list tags: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let records = match backend {
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::db::get_db_conn_instance().await;
                let store = crate::storage::SqliteGitStore::from_connection(db, true);
                store.list_refs(None).await.map_err(|err| {
                    CliError::fatal(format!("failed to list tags: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Vec::new()
            }
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| {
                    CliError::fatal(format!("failed to list tags: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            store.list_refs(None).await.map_err(|err| {
                CliError::fatal(format!("failed to list tags: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        }
    };
    let mut out = Vec::new();
    for rec in records {
        let crate::storage::RefKey::Tag { name } = rec.key else {
            continue;
        };
        let raw_target = match rec.target {
            crate::storage::RefTarget::Direct(s) | crate::storage::RefTarget::Symbolic(s) => s,
        };
        let oid = crate::internal::object_format::parse_repo_oid(&raw_target).map_err(|err| {
            CliError::fatal(format!(
                "failed to list tags: tag '{name}' points to invalid object id '{raw_target}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let short = name.strip_prefix("refs/tags/").unwrap_or(name.as_str());
        out.push((format!("refs/tags/{short}"), oid));
    }
    Ok(out)
}

pub(crate) async fn list_symbolic_refs_for_show_ref() -> CliResult<Vec<(String, String)>> {
    let scope = WorktreeScope::current();
    let wt_id = scope.worktree_id();
    let backend = crate::storage::runtime::detect_current_repo_backend().map_err(|err| {
        CliError::fatal(format!("failed to detect storage backend: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    match backend {
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::db::get_db_conn_instance().await;
                let store = crate::storage::SqliteGitStore::from_connection(db, true);
                store.list_symbolic_refs(wt_id).await.map_err(|err| {
                    CliError::fatal(format!("failed to list symbolic refs: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Ok(Vec::new())
            }
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| {
                    CliError::fatal(format!("failed to open redb git store: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            store.list_symbolic_refs(wt_id).await.map_err(|err| {
                CliError::fatal(format!("failed to list symbolic refs: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })
        }
    }
}

pub(crate) fn resolve_symref_target_hash(
    start: &str,
    sym_map: &HashMap<String, String>,
    direct_map: &HashMap<String, String>,
) -> Option<String> {
    let mut cur = sym_map.get(start)?.as_str();
    let mut visited = HashSet::new();
    visited.insert(start);
    for _ in 0..32 {
        if !visited.insert(cur) {
            return None;
        }
        if let Some(next) = sym_map.get(cur) {
            cur = next.as_str();
            continue;
        }
        return direct_map.get(cur).cloned();
    }
    None
}

async fn peel_symref_tag_hash(
    mut object_hash: git_internal::hash::ObjectHash,
    refname: &str,
) -> CliResult<Option<String>> {
    let mut seen = HashSet::new();
    let mut peeled = false;
    loop {
        if !seen.insert(object_hash) {
            return Err(
                CliError::fatal(format!("detected cycle while peeling tag '{refname}'"))
                    .with_stable_code(StableErrorCode::RepoCorrupt),
            );
        }
        match tag::load_object_trait(&object_hash).await {
            Ok(tag::TagObject::Tag(tag_obj)) => {
                peeled = true;
                object_hash = tag_obj.object_hash;
            }
            Ok(tag::TagObject::Commit(commit)) => {
                return Ok(peeled.then(|| commit.id.to_string()));
            }
            Ok(tag::TagObject::Tree(tree)) => {
                return Ok(peeled.then(|| tree.id.to_string()));
            }
            Ok(tag::TagObject::Blob(blob)) => {
                return Ok(peeled.then(|| blob.id.to_string()));
            }
            Err(_) if !peeled => return Ok(None),
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to peel annotated tag '{refname}': {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }
}

pub(crate) async fn collect_raw_show_ref_entries(
    include_head: bool,
    show_heads: bool,
    show_tags: bool,
    dereference_tags: bool,
) -> CliResult<Vec<ShowRefEntry>> {
    collect_raw_show_ref_entries_scoped(
        include_head,
        show_heads,
        show_tags,
        show_heads && show_tags,
        dereference_tags,
    )
    .await
}

async fn collect_raw_show_ref_entries_scoped(
    include_head: bool,
    show_heads: bool,
    show_tags: bool,
    include_other_refs: bool,
    dereference_tags: bool,
) -> CliResult<Vec<ShowRefEntry>> {
    let mut entries = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    if include_head
        && let Some(hash) = Head::current_commit_result()
            .await
            .map_err(|error| show_ref_branch_store_error("resolve HEAD", error))?
    {
        seen.insert("HEAD".to_string());
        entries.push(ShowRefEntry {
            hash: hash.to_string(),
            refname: String::from("HEAD"),
        });
    }

    if show_heads {
        let branches = Branch::list_branches_result(None)
            .await
            .map_err(|error| show_ref_branch_store_error("list branches", error))?;
        for branch in branches {
            let refname = format!("refs/heads/{}", branch.name);
            if seen.insert(refname.clone()) {
                entries.push(ShowRefEntry {
                    hash: branch.commit.to_string(),
                    refname,
                });
            }
        }
    }

    if include_other_refs {
        let remote_branches = Branch::list_all_remote_branches_result()
            .await
            .map_err(|error| show_ref_branch_store_error("list remote-tracking branches", error))?;
        let mut remote_branch_map: HashMap<String, String> = HashMap::new();
        for branch in &remote_branches {
            let Some(remote) = branch.remote.as_deref() else {
                continue;
            };
            let refname = remote_refname(remote, &branch.name);
            let hash = branch.commit.to_string();
            remote_branch_map.insert(refname.clone(), hash.clone());
            if seen.insert(refname.clone()) {
                entries.push(ShowRefEntry { hash, refname });
            }
        }

        // Resolve BOTH symbolic and direct (detached) remote HEADs across every
        // remote present in the ref store (including unconfigured remotes).
        let remote_heads = Head::list_all_remote_heads_result()
            .await
            .map_err(|error| show_ref_branch_store_error("list remote HEADs", error))?;
        for (remote, remote_head) in remote_heads {
            let head_refname = format!("refs/remotes/{remote}/HEAD");
            let hash_opt = match remote_head {
                Head::Branch(target) => {
                    let target_ref = remote_refname(&remote, &target);
                    remote_branch_map.get(&target_ref).cloned()
                }
                Head::Detached(oid) => Some(oid.to_string()),
            };
            if let Some(hash) = hash_opt
                && seen.insert(head_refname.clone())
            {
                entries.push(ShowRefEntry {
                    hash,
                    refname: head_refname,
                });
            }
        }
    }

    if show_tags {
        if dereference_tags {
            let tag_list = tag::list().await.map_err(show_ref_tag_list_error)?;
            for t in tag_list {
                for entry in show_ref_deref::tag_entries(t, true).await? {
                    if seen.insert(entry.refname.clone()) {
                        entries.push(entry);
                    }
                }
            }
        } else {
            let raw_tags = list_raw_tag_refs_for_show_ref().await?;
            for (refname, oid) in raw_tags {
                if seen.insert(refname.clone()) {
                    entries.push(ShowRefEntry {
                        hash: oid.to_string(),
                        refname,
                    });
                }
            }
        }
    }

    if include_other_refs {
        let generic_refs = Branch::list_generic_refs_result()
            .await
            .map_err(|error| show_ref_branch_store_error("list generic refs", error))?;
        for (refname, oid) in generic_refs {
            if seen.insert(refname.clone()) {
                entries.push(ShowRefEntry {
                    hash: oid.to_string(),
                    refname,
                });
            }
        }

        // Include any loose `.libra/refs/replace/*` entries not already recorded in DB.
        if let Ok(storage_dir) = util::try_get_storage_path(None) {
            let replace_dir = storage_dir.join("refs").join("replace");
            if let Ok(read_dir) = std::fs::read_dir(&replace_dir) {
                for dir_entry in read_dir.flatten() {
                    let Ok(ft) = dir_entry.file_type() else {
                        continue;
                    };
                    if !ft.is_file() {
                        continue;
                    }
                    let Some(name) = dir_entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    let refname = format!("refs/replace/{name}");
                    if seen.contains(&refname) {
                        continue;
                    }
                    if let Ok(raw) = std::fs::read_to_string(dir_entry.path()) {
                        let trimmed = raw.trim();
                        if let Ok(oid) = crate::internal::object_format::parse_repo_oid(trimmed) {
                            seen.insert(refname.clone());
                            entries.push(ShowRefEntry {
                                hash: oid.to_string(),
                                refname,
                            });
                        }
                    }
                }
            }
        }
    }

    // Resolve `refs/*` symbolic references in the requested scope (`--heads`,
    // `--tags`, or all refs), falling back to full cross-namespace resolution
    // so e.g. `refs/heads/alias -> refs/remotes/origin/main` resolves cleanly
    // under `show-ref --heads` on both SQLite and Redb.
    if show_heads || show_tags || include_other_refs {
        let sym_rows = list_symbolic_refs_for_show_ref().await?;
        if !sym_rows.is_empty() {
            let direct_map: HashMap<String, String> = entries
                .iter()
                .filter(|e| !e.refname.ends_with("^{}"))
                .map(|e| (e.refname.clone(), e.hash.clone()))
                .collect();
            let sym_map: HashMap<String, String> = sym_rows.iter().cloned().collect();
            for (name, _) in &sym_rows {
                if !name.starts_with("refs/") || seen.contains(name) {
                    continue;
                }
                let in_scope = if name.starts_with("refs/heads/") {
                    show_heads
                } else if name.starts_with("refs/tags/") {
                    show_tags
                } else {
                    include_other_refs
                };
                if !in_scope {
                    continue;
                }
                let resolved_hash = match resolve_symref_target_hash(name, &sym_map, &direct_map) {
                    Some(hash) => Some(hash),
                    None => Branch::resolve_full_ref_oid_result(name)
                        .await
                        .map_err(|error| {
                            show_ref_branch_store_error("resolve symbolic ref", error)
                        })?
                        .map(|oid| oid.to_string()),
                };
                if let Some(hash) = resolved_hash
                    && seen.insert(name.clone())
                {
                    let peeled_hash = if dereference_tags
                        && let Ok(oid) = crate::internal::object_format::parse_repo_oid(&hash)
                    {
                        peel_symref_tag_hash(oid, name).await?
                    } else {
                        None
                    };
                    entries.push(ShowRefEntry {
                        hash,
                        refname: name.clone(),
                    });
                    if let Some(peeled) = peeled_hash {
                        let peeled_name = format!("{name}^{{}}");
                        if seen.insert(peeled_name.clone()) {
                            entries.push(ShowRefEntry {
                                hash: peeled,
                                refname: peeled_name,
                            });
                        }
                    }
                }
            }
        }
    }

    Ok(entries)
}

fn show_ref_pattern_matches(refname: &str, pattern: &str) -> bool {
    let base_refname = refname.strip_suffix("^{}").unwrap_or(refname);
    base_refname == pattern
        || base_refname
            .strip_suffix(pattern)
            .is_some_and(|prefix| prefix.ends_with('/'))
}

fn remote_refname(remote: &str, branch_name: &str) -> String {
    if branch_name.starts_with("refs/remotes/") {
        return branch_name.to_string();
    }
    format!("refs/remotes/{remote}/{branch_name}")
}
