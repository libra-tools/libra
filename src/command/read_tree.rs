//! `libra read-tree` — read a tree object into the index. Plumbing companion to
//! `write-tree`.
//!
//! Scope (issues/543 RT-01..RT-04): reads a single tree-ish into the index:
//! - Default (no mode flag): replaces the index with `<tree-ish>` (index-only).
//! - `--reset`: resets stage-0 entries to `<tree-ish>` (discarding unmerged
//!   stages 1–3 and `intent-to-add` while preserving `skip-worktree` on paths
//!   that remain in `<tree-ish>`).
//! - `-m`/`--merge`: single-tree merge into the index; without `-u` preserves
//!   unmentioned entries and v3 extended flags (SW-04), with `-u` updates the
//!   working tree with Git's dirty/untracked protection rules.
//! - `--prefix=<prefix>`: reads `<tree-ish>` under `<prefix>` while preserving
//!   existing index entries outside `<prefix>` and rejecting overlaps,
//!   unmerged indices, `..`, and leading `/`.
//! - `-u`: guarded working-tree materialization (requires `--reset`, `-m`, or
//!   `--prefix`), with pre-first-write validation, `160000` gitlink atomic
//!   refusal on add/remove/replace, symlink no-follow via `beneath`, actual
//!   working-tree snapshotting (including recursive directory subtrees on
//!   file/symlink ↔ directory replacements), and best-effort rollback on write
//!   or index-save failure.
//! - `-n`/`--dry-run`: runs full validation and planning under a read-only
//!   no-schema-upgrade preflight without mutating the index, working tree,
//!   objects, refs, database, locks, or operation log.
//!
//! Multi-tree merges remain deferred (DEFER-RT-02).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash, get_hash_kind},
    internal::{
        index::{Index, IndexEntry, Time},
        object::{ObjectTrait, commit::Commit, tag::Tag, tree::Tree, types::ObjectType},
    },
};
use serde::Serialize;

use crate::{
    internal::{
        config::ConfigKv,
        db::{DatabaseRole, schema},
        operation::{OperationError, PinnedRequestScope, ScopeLease},
        tree_plumbing::{
            self, ReadTreeMergeError, ReadTreePrefixError, TreeObjectReader, TreePlumbingError,
        },
        worktree_io::recovery,
    },
    storage::{
        StorageBackendKind,
        config_store::ConfigStore,
        git_store::{RefKey, RefTarget},
    },
    utils::{
        beneath,
        client_storage::{
            ClientStorage, DEFAULT_CACHE_SIZE_BYTES, DEFAULT_STORAGE_THRESHOLD_BYTES,
        },
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        read_policy::{ReadPolicy, read_policy},
        storage::{Storage, local::LocalStorage, remote::RemoteStorage, tiered::TieredStorage},
        util,
    },
};

/// Fixed streaming I/O buffer size (64 KiB) for blob materialization, worktree
/// hashing, and rollback spooling.
const STREAM_BUF_SIZE: usize = 64 * 1024;
/// Maximum directory depth allowed during worktree rollback snapshotting,
/// untracked directory scans, and recursive directory removal.
const MAX_WORKTREE_SNAPSHOT_DEPTH: usize = 4096;
/// Maximum total filesystem entries captured into a single rollback snapshot.
const MAX_WORKTREE_SNAPSHOT_ENTRIES: usize = 1_000_000;
/// Maximum symlink target length loaded into memory during materialization.
const MAX_SYMLINK_TARGET_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum single non-loose (packed/remote/alternate) blob memory budget during
/// `read-tree -u`. Local loose blobs stream directly in O(1) RAM via
/// [`LooseBlobVerifyingReader`] without hitting this cap.
const MAX_NON_LOOSE_BLOB_BYTES: u64 = 64 * 1024 * 1024;
/// Bounded remote type-probe ceiling in `libra_core::utils::storage` (4 MiB).
const REMOTE_TYPE_PROBE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const READ_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra read-tree HEAD                  Replace the index with HEAD's tree
    libra read-tree -u --reset HEAD       Reset index and working tree to HEAD
    libra read-tree -n --reset -u HEAD    Dry-run reset+update without writing
    libra read-tree --prefix=sub/ HEAD    Read HEAD's tree under index prefix sub/
    libra --json read-tree HEAD           Structured JSON output for agents";

/// Read a tree object into the index, optionally updating the working tree.
#[derive(Parser, Debug)]
#[command(after_help = READ_TREE_EXAMPLES)]
pub struct ReadTreeArgs {
    /// Use this index file instead of `.libra/index` (a Libra flag standing
    /// in for Git's GIT_INDEX_FILE env; the file is created if missing).
    #[clap(long = "index-file", value_name = "PATH")]
    pub index_file: Option<String>,

    /// Merge the tree into the current index instead of replacing it.
    /// Mutually exclusive with `--reset` and `--prefix`.
    #[clap(short = 'm', long = "merge")]
    pub merge: bool,

    /// Reset the index to the target tree: discards unmerged stages (1–3) and
    /// `intent-to-add` placeholders while preserving `skip-worktree` on paths
    /// that remain in the target tree. Mutually exclusive with `-m`/`--merge`
    /// and `--prefix`.
    #[clap(long = "reset")]
    pub reset: bool,

    /// Update the working tree to match the resulting index. Requires `-m`,
    /// `--reset`, or `--prefix`. Warning: with `--reset`, overwrites local
    /// modifications and colliding untracked paths at target locations.
    #[clap(short = 'u')]
    pub update: bool,

    /// Dry-run: validate the tree, options, and working-tree plan without
    /// writing the index, working tree, objects, refs, database, or locks.
    #[clap(short = 'n', long = "dry-run")]
    pub dry_run: bool,

    /// Read the tree under the given index path prefix instead of replacing
    /// the entire index. Mutually exclusive with `-m`/`--merge` and `--reset`.
    #[clap(long = "prefix", value_name = "PREFIX")]
    pub prefix: Option<String>,

    /// Empty the index without reading any tree.
    #[clap(long = "empty")]
    pub empty: bool,

    /// One to three tree-ishes to read: a tree object id, a commit id/ref/tag
    /// (peeled to its tree), or a branch name / `HEAD`. Two or three trees
    /// require `-m`/`--merge` (performing a 2-way fast-forward or 3-way merge).
    #[clap(value_name = "TREE-ISH")]
    pub tree_ish: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ReadTreeOutput {
    tree: String,
    entries: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntrySpec {
    hash: ObjectHash,
    mode: u32,
    skip_worktree: bool,
}

#[derive(Debug)]
struct IndexFileSnapshot {
    resolved_path: PathBuf,
    existed: bool,
    bytes: Vec<u8>,
    #[cfg(unix)]
    mode: Option<u32>,
}

#[derive(Debug, Clone)]
enum FsNodeSnapshot {
    Missing,
    RegularFile {
        /// Path to the spooled backup file inside `WorktreeRollbackState`'s
        /// private `0o700` temporary spool directory (never held in RAM).
        spool_path: PathBuf,
        #[cfg(unix)]
        mode: u32,
    },
    Symlink {
        target: Vec<u8>,
    },
    Directory {
        #[cfg(unix)]
        mode: u32,
        children: BTreeMap<OsString, FsNodeSnapshot>,
    },
}

#[derive(Debug, Default)]
struct PlanStats {
    changed_only: usize,
    unrelated_access: usize,
    per_path_stats: BTreeMap<String, usize>,
    per_path_blob_reads: BTreeMap<String, usize>,
}

impl PlanStats {
    fn record_stat(&mut self, path: &str) {
        *self.per_path_stats.entry(path.to_string()).or_insert(0) += 1;
    }

    fn record_blob_read(&mut self, path: &str) {
        *self
            .per_path_blob_reads
            .entry(path.to_string())
            .or_insert(0) += 1;
    }

    #[cfg(debug_assertions)]
    fn write_if_requested(&self) {
        if !debug_test_hooks_enabled() {
            return;
        }
        let Ok(stats_path) = std::env::var("LIBRA_TEST_READ_TREE_STATS_PATH") else {
            return;
        };
        #[derive(Serialize)]
        struct StatsReport<'a> {
            changed_only: usize,
            unrelated_access: usize,
            per_path_stats: &'a BTreeMap<String, usize>,
            per_path_blob_reads: &'a BTreeMap<String, usize>,
        }
        let report = StatsReport {
            changed_only: self.changed_only,
            unrelated_access: self.unrelated_access,
            per_path_stats: &self.per_path_stats,
            per_path_blob_reads: &self.per_path_blob_reads,
        };
        if let Ok(json) = serde_json::to_vec_pretty(&report) {
            let _ = fs::write(stats_path, json);
        }
    }

    #[cfg(not(debug_assertions))]
    fn write_if_requested(&self) {}
}

/// Target worktree write descriptor — stores ONLY metadata `(path, oid, mode)`,
/// never full blob bytes, so planning scales O(paths) rather than O(total bytes).
#[derive(Debug, Clone)]
struct WorktreeWriteOp {
    path: String,
    oid: ObjectHash,
    mode: u32,
}

#[derive(Debug)]
struct WorktreeUpdatePlan {
    to_delete: Vec<String>,
    to_write: Vec<WorktreeWriteOp>,
    stats: PlanStats,
}

#[derive(Debug)]
struct WorktreeRollbackSpool {
    spool_parent: PathBuf,
    temp_dir: Option<tempfile::TempDir>,
    next_file_id: u64,
    entry_count: usize,
    max_entries: usize,
    max_depth: usize,
}

impl WorktreeRollbackSpool {
    fn with_limits(spool_parent: PathBuf, max_entries: usize, max_depth: usize) -> Self {
        Self {
            spool_parent,
            temp_dir: None,
            next_file_id: 0,
            entry_count: 0,
            max_entries,
            max_depth,
        }
    }

    fn remaining_entries(&self) -> usize {
        self.max_entries.saturating_sub(self.entry_count)
    }

    fn charge_entry(&mut self) -> io::Result<()> {
        self.entry_count = self.entry_count.saturating_add(1);
        if self.entry_count > self.max_entries {
            return Err(io::Error::other(format!(
                "worktree rollback snapshot exceeded maximum entry limit ({})",
                self.max_entries
            )));
        }
        Ok(())
    }

    fn ensure_dir(&mut self) -> io::Result<&Path> {
        if self.temp_dir.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("read-tree-rollback-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(fs::Permissions::from_mode(0o700));
            }
            let temp_dir = builder.tempdir_in(&self.spool_parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(temp_dir.path(), fs::Permissions::from_mode(0o700))?;
            }
            self.temp_dir = Some(temp_dir);
        }
        self.temp_dir
            .as_ref()
            .map(tempfile::TempDir::path)
            .ok_or_else(|| io::Error::other("rollback spool directory unavailable"))
    }

    fn spool_regular_file(&mut self, src: &mut fs::File) -> io::Result<PathBuf> {
        let dir = self.ensure_dir()?.to_path_buf();
        let backup_path = dir.join(format!("entry-{}", self.next_file_id));
        self.next_file_id = self.next_file_id.saturating_add(1);

        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut dst = opts.open(&backup_path)?;
        stream_copy_bounded_buf(src, &mut dst)?;
        dst.flush()?;
        Ok(backup_path)
    }

    fn into_temp_dir(self) -> Option<tempfile::TempDir> {
        self.temp_dir
    }
}

#[derive(Debug)]
struct WorktreeRollbackState {
    /// Private `0o700` spool directory holding regular-file backups on disk.
    /// Automatically deleted when `WorktreeRollbackState` drops.
    _spool_dir: Option<tempfile::TempDir>,
    /// Original state of target paths and replaced file/symlink ancestors
    /// captured BEFORE any worktree mutation.
    nodes: BTreeMap<PathBuf, FsNodeSnapshot>,
    /// Pre-existing ancestor directories (shallowest first) of deleted paths,
    /// with their original Unix mode so pruned empty parents can be recreated.
    preserved_dirs: BTreeMap<PathBuf, u32>,
    /// Ancestor directories that did not exist before Phase C and may be
    /// created while materializing target paths.
    created_dirs: BTreeSet<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateMode {
    Reset,
    Merge,
    Prefix,
}

pub async fn execute(args: ReadTreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Resolves the tree-ish, computes the target index, and
/// optionally validates/applies guarded working-tree updates and saves the
/// target index.
pub async fn execute_safe(args: ReadTreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let mode_count =
        usize::from(args.merge) + usize::from(args.reset) + usize::from(args.prefix.is_some());
    if mode_count > 1 {
        return Err(CliError::fatal("Which one? -m, --reset, or --prefix?")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }
    if args.update && mode_count == 0 {
        return Err(
            CliError::fatal("-u is meaningless without -m, --reset, or --prefix")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }
    if args.empty {
        if !args.tree_ish.is_empty() || mode_count > 0 || args.update {
            return Err(CliError::fatal(
                "--empty cannot be combined with <TREE-ISH> or -m/--reset/--prefix/-u",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
    } else {
        if args.tree_ish.is_empty() {
            return Err(CliError::command_usage(
                "read-tree requires at least one <TREE-ISH> argument (or --empty)",
            ));
        }
        if args.tree_ish.len() > 3 {
            return Err(CliError::fatal("read-tree accepts at most 3 trees")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        if args.prefix.is_some() && args.tree_ish.len() != 1 {
            return Err(CliError::fatal("--prefix requires a single tree")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        if args.reset && args.tree_ish.len() != 1 {
            return Err(CliError::fatal("--reset requires a single tree")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        if args.tree_ish.len() > 1 && !args.merge {
            return Err(CliError::fatal("multi-tree read-tree requires -m/--merge")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
    }

    let cwd = std::env::current_dir().map_err(|e| {
        CliError::fatal(format!("failed to determine current directory: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let scope = PinnedRequestScope::try_resolve(cwd.clone())
        .map_err(|e| {
            CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .ok_or_else(CliError::repo_not_found)?;

    // RT-03 zero-write contract: dry-run never opens a read-write DB or
    // acquires a ScopeLease lock file on disk.
    let _lease = if args.dry_run
        || std::env::var(crate::internal::operation::middleware::OPERATION_SCOPE_LEASE_HELD_ENV)
            .as_deref()
            == Ok("1")
    {
        None
    } else {
        let repo_id = recovery::resolve_repo_id_for_scope(&scope)
            .await
            .map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        Some(ScopeLease::acquire(&scope, &repo_id).await.map_err(|e| {
            match e {
                OperationError::LeaseBusy { .. }
                | OperationError::ResetRecoveryPending { .. }
                | OperationError::WorktreeDetached { .. } => CliError::conflict(e.to_string())
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                other => CliError::fatal(other.to_string())
                    .with_stable_code(StableErrorCode::IoReadFailed),
            }
        })?)
    };

    let repo_index_path = scope.gitdir.join("index");
    let index_path = match args.index_file.as_deref() {
        Some(raw) => resolve_and_validate_index_file(raw, &cwd)?,
        None => repo_index_path.clone(),
    };
    let is_repo_index = is_same_index_target(&index_path, &repo_index_path);

    // Phase A (index preflight): before touching the working tree, verify the
    // resolved index target is writable and snapshot its bytes & permissions.
    let old_index_snapshot = if args.dry_run {
        verify_index_path_writable_readonly(&index_path)?;
        None
    } else {
        Some(preflight_and_snapshot_index(&index_path)?)
    };

    let storage = if args.dry_run {
        open_readonly_object_storage(&scope).await?
    } else {
        let storage = util::try_objects_storage().map_err(|error| {
            CliError::fatal(format!("failed to open object storage: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        ReadTreeObjectStore::Client(storage)
    };

    let mut tree_ids = Vec::with_capacity(args.tree_ish.len());
    for spec in &args.tree_ish {
        let resolved = if args.dry_run {
            resolve_tree_ish_readonly(&scope, spec, &storage).await?
        } else {
            resolve_tree_ish(spec).await?
        };
        tree_ids.push(resolved);
    }
    let tree_id = tree_ids
        .last()
        .copied()
        .unwrap_or_else(|| ObjectHash::from_type_and_data(ObjectType::Tree, &[]));
    let tree_label = args.tree_ish.join(" ");

    let old_index_mtime = fs::metadata(&index_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let old_index = if index_path.exists() {
        Index::load(&index_path).map_err(|error| {
            CliError::fatal(format!("failed to load index: {error}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?
    } else {
        Index::new()
    };

    let (mut target_index, prefix_added_paths) = if args.empty {
        (Index::new(), None)
    } else if let Some(prefix) = args.prefix.as_deref() {
        let (next, added) = tree_plumbing::read_tree_into_index_with_prefix_and_reader(
            &tree_id, prefix, &old_index, &storage,
        )
        .map_err(|error| map_read_tree_prefix_error(&tree_label, error))?;
        (next, Some(added))
    } else if args.merge {
        match tree_ids.as_slice() {
            [single] => {
                if args.update {
                    if has_unmerged_stages(&old_index) {
                        return Err(CliError::fatal(
                            "You need to resolve your current index first",
                        )
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                        .with_exit_code(128));
                    }
                    let next =
                        build_single_tree_merge_index(single, &old_index, &tree_label, &storage)?;
                    (next, None)
                } else {
                    // GC-RT-04: preserve existing SW-04 `-m` index-only semantics.
                    let mut current = Index::load(&index_path).unwrap_or_else(|_| Index::new());
                    tree_plumbing::merge_tree_into_index_with_reader(
                        single,
                        &mut current,
                        &storage,
                    )
                    .map_err(|error| map_tree_plumbing_error(&tree_label, error))?;
                    (current, None)
                }
            }
            [old_tree, new_tree] => {
                let next = tree_plumbing::twoway_merge_trees_into_index_with_reader(
                    old_tree, new_tree, &old_index, &storage,
                )
                .map_err(|error| map_read_tree_merge_error(&tree_label, error))?;
                (next, None)
            }
            [base_tree, ours_tree, theirs_tree] => {
                let next = tree_plumbing::threeway_merge_trees_into_index_with_reader(
                    base_tree,
                    ours_tree,
                    theirs_tree,
                    &old_index,
                    &storage,
                )
                .map_err(|error| map_read_tree_merge_error(&tree_label, error))?;
                (next, None)
            }
            _ => {
                return Err(CliError::fatal("read-tree accepts at most 3 trees")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128));
            }
        }
    } else if args.reset {
        let skip_worktree_paths: HashSet<String> = old_index
            .tracked_entries(0)
            .into_iter()
            .filter(|entry| entry.flags.skip_worktree)
            .map(|entry| entry.name.clone())
            .collect();
        let mut next = tree_plumbing::read_tree_into_index_with_reader(&tree_id, &storage)
            .map_err(|error| map_tree_plumbing_error(&tree_label, error))?;
        for path in &skip_worktree_paths {
            let _ = crate::utils::index_ext::set_skip_worktree(&mut next, path, true);
        }
        (next, None)
    } else {
        let next = tree_plumbing::read_tree_into_index_with_reader(&tree_id, &storage)
            .map_err(|error| map_tree_plumbing_error(&tree_label, error))?;
        (next, None)
    };

    let update_mode = if args.reset {
        Some(UpdateMode::Reset)
    } else if args.merge {
        Some(UpdateMode::Merge)
    } else if args.prefix.is_some() {
        Some(UpdateMode::Prefix)
    } else {
        None
    };

    // Pin the worktree root descriptor ONCE across planning, snapshotting,
    // materialization, stat-cache refresh, and rollback so concurrent path
    // swaps cannot escape the worktree root.
    let worktree_root_fd = if args.update {
        Some(beneath::open_root(&scope.worktree_root).map_err(|error| {
            CliError::fatal(format!(
                "failed to open worktree root '{}': {error}",
                scope.worktree_root.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?)
    } else {
        None
    };

    let mut worktree_plan = if let Some(root_fd) = worktree_root_fd.as_ref() {
        let mode = update_mode.ok_or_else(|| {
            CliError::fatal("-u is meaningless without -m, --reset, or --prefix")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })?;
        Some(build_worktree_update_plan(
            root_fd,
            mode,
            &old_index,
            old_index_mtime,
            &target_index,
            prefix_added_paths.as_deref(),
            &storage,
        )?)
    } else {
        None
    };

    let entries: usize = (0u8..=3)
        .map(|stage| target_index.tracked_entries(stage).len())
        .sum();

    if args.dry_run {
        if let Some(plan) = &worktree_plan {
            plan.stats.write_if_requested();
        }
        return emit_read_tree_result(&tree_id, entries, true, output);
    }

    let snapshot = old_index_snapshot.ok_or_else(|| {
        CliError::fatal("internal error: missing index snapshot for non-dry-run")
            .with_stable_code(StableErrorCode::InternalInvariant)
    })?;

    // Phase B & C: snapshot affected working-tree paths into a private 0o700
    // disk spool and apply mutations strictly through the pinned `root_fd`.
    let mut rollback_state: Option<WorktreeRollbackState> = None;
    if let (Some(root_fd), Some(plan)) = (worktree_root_fd.as_ref(), worktree_plan.as_mut()) {
        let state =
            capture_worktree_rollback_state(root_fd, &scope.storage, plan).map_err(|error| {
                CliError::fatal(format!(
                    "failed to snapshot working tree before update: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;

        if let Err(apply_err) = apply_worktree_plan(root_fd, plan, &storage) {
            let restore_issues = rollback_worktree(root_fd, &state);
            return Err(format_rollback_error(
                format!("failed to update working tree: {apply_err}"),
                &restore_issues,
                None,
            ));
        }

        // Preserve stat cache on unchanged entries and refresh materialized entries
        // strictly through `root_fd` so `status` / `diff-files` observe a clean index.
        refresh_index_stat_cache(&mut target_index, &old_index, plan, root_fd);
        rollback_state = Some(state);
    }

    // Phase D: atomically save target index; roll back worktree + index on failure.
    if let Err(save_err) = save_target_index(&target_index, &snapshot, is_repo_index) {
        let index_restore_err = restore_index_snapshot(&snapshot).err();
        let restore_issues = match (worktree_root_fd.as_ref(), rollback_state.as_ref()) {
            (Some(root_fd), Some(state)) => rollback_worktree(root_fd, state),
            _ => Vec::new(),
        };
        return Err(format_rollback_error(
            format!("failed to save index: {save_err}"),
            &restore_issues,
            index_restore_err.as_ref(),
        ));
    }

    if let Some(plan) = &worktree_plan {
        plan.stats.write_if_requested();
    }

    emit_read_tree_result(&tree_id, entries, false, output)
}

fn emit_read_tree_result(
    tree_id: &ObjectHash,
    entries: usize,
    dry_run: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        emit_json_data(
            "read-tree",
            &ReadTreeOutput {
                tree: tree_id.to_string(),
                entries,
                dry_run,
            },
            output,
        )
    } else {
        Ok(())
    }
}

fn map_tree_plumbing_error(tree_ish: &str, error: TreePlumbingError) -> CliError {
    CliError::fatal(format!("failed to read tree '{tree_ish}': {error}"))
        .with_stable_code(StableErrorCode::RepoStateInvalid)
}

fn map_read_tree_prefix_error(tree_ish: &str, error: ReadTreePrefixError) -> CliError {
    match error {
        ReadTreePrefixError::InvalidPrefix(msg) => CliError::fatal(msg)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128),
        ReadTreePrefixError::PrefixOverlap { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
        ReadTreePrefixError::UnmergedIndex => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
        ReadTreePrefixError::Plumbing(inner) => map_tree_plumbing_error(tree_ish, inner),
    }
}

fn map_read_tree_merge_error(tree_label: &str, error: ReadTreeMergeError) -> CliError {
    match error {
        ReadTreeMergeError::UnmergedIndex
        | ReadTreeMergeError::EntryNotUpToDate { .. }
        | ReadTreeMergeError::EntryWouldBeOverwritten { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(128),
        ReadTreeMergeError::Plumbing(inner) => map_tree_plumbing_error(tree_label, inner),
    }
}

fn has_unmerged_stages(index: &Index) -> bool {
    (1..=3).any(|stage| !index.tracked_entries(stage).is_empty())
}

fn build_single_tree_merge_index(
    tree_id: &ObjectHash,
    old_index: &Index,
    tree_ish: &str,
    storage: &ReadTreeObjectStore,
) -> CliResult<Index> {
    let skip_worktree_paths: HashSet<String> = old_index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.flags.skip_worktree)
        .map(|entry| entry.name.clone())
        .collect();
    let mut next = tree_plumbing::read_tree_into_index_with_reader(tree_id, storage)
        .map_err(|error| map_tree_plumbing_error(tree_ish, error))?;
    for path in &skip_worktree_paths {
        let _ = crate::utils::index_ext::set_skip_worktree(&mut next, path, true);
    }
    Ok(next)
}

fn is_same_index_target(index_path: &Path, repo_index_path: &Path) -> bool {
    if index_path == repo_index_path {
        return true;
    }
    match (
        fs::canonicalize(index_path),
        fs::canonicalize(repo_index_path),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn validate_relative_worktree_path(raw: &str) -> CliResult<PathBuf> {
    let path = Path::new(raw);
    let mut components = path.components();
    let first = components.next();
    if raw.is_empty()
        || path.is_absolute()
        || !matches!(first, Some(Component::Normal(_)))
        || components.any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(
            CliError::fatal(format!("unsafe path '{raw}' in read-tree index/tree"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128),
        );
    }
    if matches!(
        first,
        Some(Component::Normal(name)) if name.to_string_lossy().eq_ignore_ascii_case(".libra")
    ) {
        return Err(CliError::fatal(format!(
            "read-tree path '{raw}' targets repository metadata"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }
    Ok(path.to_path_buf())
}

fn collect_stage0(index: &Index) -> CliResult<BTreeMap<String, EntrySpec>> {
    let mut out = BTreeMap::new();
    for entry in index.tracked_entries(0) {
        validate_relative_worktree_path(&entry.name)?;
        out.insert(
            entry.name.clone(),
            EntrySpec {
                hash: entry.hash,
                mode: entry.mode,
                skip_worktree: entry.flags.skip_worktree,
            },
        );
    }
    Ok(out)
}

fn is_gitlink_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o160000
}

fn is_symlink_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o120000
}

#[cfg(unix)]
fn is_executable_mode(mode: u32) -> bool {
    (mode & 0o170000) == 0o100000 && (mode & 0o111) != 0
}

/// Reject worktree plans that contain paths which collide under case-insensitive
/// filesystem semantics (Windows `OBJ_CASE_INSENSITIVE`), covering both direct
/// Fold a repo-relative path using Windows-compatible ordinal uppercase
/// semantics (matching NT `OBJ_CASE_INSENSITIVE` / `$UpCase`, where e.g.
/// Greek `σ` U+03C3 and final `ς` U+03C2 both fold to `Σ` U+03A3).
#[cfg(windows)]
fn windows_ordinal_case_key(path: &str) -> String {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlUpcaseUnicodeChar(source_character: u16) -> u16;
    }
    let upcased: Vec<u16> = path
        .encode_utf16()
        .map(|unit| {
            // SAFETY: `RtlUpcaseUnicodeChar` is a pure ntdll value transform
            // on a single UTF-16 code unit matching `OBJ_CASE_INSENSITIVE`.
            unsafe { RtlUpcaseUnicodeChar(unit) }
        })
        .collect();
    String::from_utf16_lossy(&upcased)
}

/// Cross-platform Windows-compatible ordinal case-fold key for tests and
/// non-Windows compilation (matches Unicode simple uppercase / `$UpCase`
/// equivalences including `σ`/`ς` → `Σ` and BMP compatibility symbols).
#[cfg(not(windows))]
#[cfg_attr(not(test), allow(dead_code))]
fn windows_ordinal_case_key(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '\u{212A}' => out.push('K'),
            '\u{212B}' => out.push('Å'),
            '\u{1E9E}' => out.push_str("SS"),
            '\u{03F4}' => out.push('Θ'),
            '\u{2126}' => out.push('Ω'),
            other => {
                for upper in other.to_uppercase() {
                    out.push(upper);
                }
            }
        }
    }
    out
}

/// case collisions (`Readme` vs `README`, `σ` vs `ς`) and case-insensitive
/// file/directory ancestor collisions (`dir` vs `Dir/child`).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn validate_case_insensitive_plan_collisions<'a>(
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    let mut seen_files: HashMap<String, String> = HashMap::new();
    let mut seen_dirs: HashMap<String, String> = HashMap::new();

    for path in paths {
        let folded = windows_ordinal_case_key(path);
        if let Some(prev) = seen_files.get(&folded) {
            if prev != path {
                return Err(format!(
                    "case-insensitive path collision between '{prev}' and '{path}'"
                ));
            }
            continue;
        }
        if let Some(descendant) = seen_dirs.get(&folded) {
            return Err(format!(
                "case-insensitive file/directory collision between '{path}' and '{descendant}'"
            ));
        }

        let mut ancestor = String::new();
        let mut parts = folded.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            if !ancestor.is_empty() {
                ancestor.push('/');
            }
            ancestor.push_str(part);
            if let Some(blocker) = seen_files.get(&ancestor) {
                return Err(format!(
                    "case-insensitive file/directory collision between '{blocker}' and '{path}'"
                ));
            }
            seen_dirs
                .entry(ancestor.clone())
                .or_insert_with(|| path.to_string());
        }

        seen_files.insert(folded, path.to_string());
    }

    Ok(())
}

/// Pre-first-write validation for platforms that cannot materialize or unlink
/// symlinks via descriptor-relative `beneath` operations (Windows). Rejects any
/// plan that writes a symlink, deletes a symlink, overwrites a symlink leaf or
/// ancestor, or replaces a directory containing a symlink before touching the
/// working tree.
#[cfg_attr(all(unix, not(test)), allow(dead_code))]
fn validate_platform_symlink_support(
    root_fd: &fs::File,
    plan: &WorktreeUpdatePlan,
) -> CliResult<()> {
    let unsupported = |path: &str| {
        CliError::fatal(format!(
            "read-tree -u cannot materialize or remove symlink at '{path}' on this platform"
        ))
        .with_stable_code(StableErrorCode::Unsupported)
        .with_exit_code(128)
    };
    let inspect_err = |path: &str, err: io::Error| {
        CliError::fatal(format!("failed to inspect worktree path '{path}': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    };

    for path_str in &plan.to_delete {
        match beneath::lstat_beneath(root_fd, Path::new(path_str)) {
            Ok(stat) if stat.is_symlink => return Err(unsupported(path_str)),
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                return Err(unsupported(path_str));
            }
            Err(err) => return Err(inspect_err(path_str, err)),
        }
    }

    for op in &plan.to_write {
        if is_symlink_mode(op.mode) {
            return Err(unsupported(&op.path));
        }
        let rel = Path::new(&op.path);
        let parts: Vec<OsString> = rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(part) => Some(part.to_os_string()),
                _ => None,
            })
            .collect();
        let Some((leaf, ancestors)) = parts.split_last() else {
            continue;
        };

        let mut cur_dir = beneath::open_beneath(root_fd, Path::new("."))
            .map_err(|err| inspect_err(&op.path, err))?;
        let mut ancestor_cursor = PathBuf::new();
        let mut ancestors_all_dirs = true;
        for part in ancestors {
            ancestor_cursor.push(part);
            match beneath::lstat_beneath(&cur_dir, Path::new(part)) {
                Ok(stat) if stat.is_symlink => {
                    return Err(unsupported(&ancestor_cursor.to_string_lossy()));
                }
                Ok(stat) if stat.is_dir => {
                    cur_dir = beneath::open_beneath(&cur_dir, Path::new(part))
                        .map_err(|err| inspect_err(&ancestor_cursor.to_string_lossy(), err))?;
                }
                Ok(_) => {
                    ancestors_all_dirs = false;
                    break;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    ancestors_all_dirs = false;
                    break;
                }
                Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                    return Err(unsupported(&ancestor_cursor.to_string_lossy()));
                }
                Err(err) => return Err(inspect_err(&ancestor_cursor.to_string_lossy(), err)),
            }
        }
        if !ancestors_all_dirs {
            continue;
        }

        match beneath::lstat_beneath(&cur_dir, Path::new(leaf)) {
            Ok(stat) if stat.is_symlink => return Err(unsupported(&op.path)),
            Ok(stat) if stat.is_dir => {
                let start_fd = beneath::open_beneath(&cur_dir, Path::new(leaf))
                    .map_err(|err| inspect_err(&op.path, err))?;
                let mut remaining = MAX_WORKTREE_SNAPSHOT_ENTRIES;
                let start_pending = read_dir_entry_names_pinned(&start_fd, remaining)
                    .map_err(|err| inspect_err(&op.path, err))?;
                remaining = remaining.saturating_sub(start_pending.len());
                let mut stack: Vec<(fs::File, PathBuf, Vec<OsString>)> =
                    vec![(start_fd, rel.to_path_buf(), start_pending)];
                while !stack.is_empty() {
                    let current_depth = stack.len();
                    let next_child = stack.last_mut().and_then(|(_, _, pending)| pending.pop());
                    let Some(child_name) = next_child else {
                        let _ = stack.pop();
                        continue;
                    };
                    let (child_rel, child_stat) = {
                        let Some((dir_fd, dir_rel, _)) = stack.last() else {
                            break;
                        };
                        let child_rel = dir_rel.join(&child_name);
                        let stat = match beneath::lstat_beneath(dir_fd, Path::new(&child_name)) {
                            Ok(stat) => stat,
                            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                                return Err(unsupported(&child_rel.to_string_lossy()));
                            }
                            Err(err) => return Err(inspect_err(&child_rel.to_string_lossy(), err)),
                        };
                        (child_rel, stat)
                    };
                    if child_stat.is_symlink {
                        return Err(unsupported(&child_rel.to_string_lossy()));
                    }
                    if child_stat.is_dir {
                        if current_depth > MAX_WORKTREE_SNAPSHOT_DEPTH {
                            return Err(inspect_err(
                                &child_rel.to_string_lossy(),
                                io::Error::other(format!(
                                    "directory inspection exceeded maximum depth ({MAX_WORKTREE_SNAPSHOT_DEPTH})"
                                )),
                            ));
                        }
                        let child_fd = {
                            let Some((dir_fd, _, _)) = stack.last() else {
                                break;
                            };
                            beneath::open_beneath(dir_fd, Path::new(&child_name))
                                .map_err(|err| inspect_err(&child_rel.to_string_lossy(), err))?
                        };
                        let child_pending = read_dir_entry_names_pinned(&child_fd, remaining)
                            .map_err(|err| inspect_err(&child_rel.to_string_lossy(), err))?;
                        remaining = remaining.saturating_sub(child_pending.len());
                        stack.push((child_fd, child_rel, child_pending));
                    }
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                return Err(unsupported(&op.path));
            }
            Err(err) => return Err(inspect_err(&op.path, err)),
        }
    }

    Ok(())
}

fn build_worktree_update_plan(
    root_fd: &fs::File,
    mode: UpdateMode,
    old_index: &Index,
    old_index_mtime: Option<std::time::SystemTime>,
    target_index: &Index,
    prefix_added_paths: Option<&[String]>,
    storage: &ReadTreeObjectStore,
) -> CliResult<WorktreeUpdatePlan> {
    build_worktree_update_plan_with_non_loose_limit(
        root_fd,
        mode,
        old_index,
        old_index_mtime,
        target_index,
        prefix_added_paths,
        storage,
        MAX_NON_LOOSE_BLOB_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_worktree_update_plan_with_non_loose_limit(
    root_fd: &fs::File,
    mode: UpdateMode,
    old_index: &Index,
    old_index_mtime: Option<std::time::SystemTime>,
    target_index: &Index,
    prefix_added_paths: Option<&[String]>,
    storage: &ReadTreeObjectStore,
    max_non_loose_blob_bytes: u64,
) -> CliResult<WorktreeUpdatePlan> {
    let old_map = collect_stage0(old_index)?;
    let target_map = collect_stage0(target_index)?;
    let mut unmerged_set = BTreeSet::new();
    for stage in 1..=3 {
        for entry in old_index.tracked_entries(stage) {
            validate_relative_worktree_path(&entry.name)?;
            unmerged_set.insert(entry.name.clone());
        }
    }
    let mut target_unmerged_set = BTreeSet::new();
    let mut target_unmerged_gitlinks = BTreeSet::new();
    for stage in 1..=3 {
        for entry in target_index.tracked_entries(stage) {
            validate_relative_worktree_path(&entry.name)?;
            target_unmerged_set.insert(entry.name.clone());
            if is_gitlink_mode(entry.mode) {
                target_unmerged_gitlinks.insert(entry.name.clone());
            }
        }
    }

    // Enforce pre-first-write `160000` gitlink policy (ADR-RT-02):
    // unchanged 160000 is a worktree no-op; any add, remove, or replace fails
    // atomically before touching the index or working tree.
    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    for path in old_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in target_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in &unmerged_set {
        all_paths.insert(path.as_str());
    }
    for path in &target_unmerged_set {
        all_paths.insert(path.as_str());
    }
    for path in &all_paths {
        let old_spec = old_map.get(*path).copied();
        let target_spec = target_map.get(*path).copied();
        let old_gitlink = old_spec.is_some_and(|s| is_gitlink_mode(s.mode));
        let new_gitlink = target_spec.is_some_and(|s| is_gitlink_mode(s.mode))
            || target_unmerged_gitlinks.contains(*path);
        if old_gitlink || new_gitlink {
            let unchanged_gitlink = old_gitlink
                && new_gitlink
                && !target_unmerged_gitlinks.contains(*path)
                && old_spec.map(|s| s.hash) == target_spec.map(|s| s.hash);
            if !unchanged_gitlink {
                return Err(CliError::fatal(format!(
                    "read-tree -u cannot add, remove, or replace gitlink (160000) entry '{path}'"
                ))
                .with_stable_code(StableErrorCode::Unsupported)
                .with_exit_code(128));
            }
        }
    }

    let mut stats = PlanStats::default();
    let mut to_delete: Vec<String> = Vec::new();
    let mut to_write_specs: Vec<(String, EntrySpec)> = Vec::new();

    match mode {
        UpdateMode::Prefix => {
            let added = prefix_added_paths.unwrap_or(&[]);
            for path in added {
                let Some(spec) = target_map.get(path).copied() else {
                    continue;
                };
                if is_gitlink_mode(spec.mode) {
                    continue;
                }
                stats.record_stat(path);
                if has_untracked_collision(root_fd, Path::new(path), &BTreeSet::new())? {
                    return Err(CliError::fatal(format!(
                        "Untracked working tree file '{path}' would be overwritten by merge."
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_exit_code(128));
                }
                stats.changed_only += 1;
                to_write_specs.push((path.clone(), spec));
            }
        }
        UpdateMode::Merge => {
            // Collect all paths being removed so file↔dir transitions where the
            // blocking entry is itself a tracked entry being removed are allowed.
            let removed_set: BTreeSet<PathBuf> = old_map
                .keys()
                .filter(|path| {
                    !target_map.contains_key(*path) && !target_unmerged_set.contains(*path)
                })
                .map(PathBuf::from)
                .collect();

            for path in &all_paths {
                let old_spec = old_map.get(*path).copied();
                let target_spec = target_map.get(*path).copied();
                if target_unmerged_set.contains(*path) {
                    // 3-way merge conflict (stages 1..=3): verify the working tree
                    // matches the pre-merge index entry so local edits are not lost,
                    // and leave the working-tree file untouched (matching Git).
                    if let Some(old) = old_spec
                        && !old.skip_worktree
                    {
                        stats.record_stat(path);
                        if !worktree_matches_entry(root_fd, Path::new(path), &old)? {
                            return Err(CliError::fatal(format!(
                                "Entry '{path}' not uptodate. Cannot merge."
                            ))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                            .with_exit_code(128));
                        }
                    }
                    continue;
                }
                if target_spec.is_some_and(|s| is_gitlink_mode(s.mode)) {
                    continue;
                }
                match (old_spec, target_spec) {
                    (Some(old), Some(target))
                        if old.hash == target.hash && old.mode == target.mode =>
                    {
                        // Unchanged entry in 1-way `-m -u`: leave worktree untouched.
                    }
                    (Some(old), Some(target)) => {
                        if target.skip_worktree {
                            continue;
                        }
                        stats.record_stat(path);
                        if !worktree_matches_entry(root_fd, Path::new(path), &old)? {
                            return Err(CliError::fatal(format!(
                                "Entry '{path}' not uptodate. Cannot merge."
                            ))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                            .with_exit_code(128));
                        }
                        stats.changed_only += 1;
                        to_write_specs.push(((*path).to_string(), target));
                    }
                    (Some(old), None) => {
                        if old.skip_worktree {
                            continue;
                        }
                        stats.record_stat(path);
                        if !worktree_matches_entry(root_fd, Path::new(path), &old)? {
                            return Err(CliError::fatal(format!(
                                "Entry '{path}' not uptodate. Cannot merge."
                            ))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                            .with_exit_code(128));
                        }
                        stats.changed_only += 1;
                        to_delete.push((*path).to_string());
                    }
                    (None, Some(target)) => {
                        stats.record_stat(path);
                        if has_untracked_collision(root_fd, Path::new(path), &removed_set)? {
                            return Err(CliError::fatal(format!(
                                "Untracked working tree file '{path}' would be overwritten by merge."
                            ))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                            .with_exit_code(128));
                        }
                        stats.changed_only += 1;
                        to_write_specs.push(((*path).to_string(), target));
                    }
                    (None, None) => {}
                }
            }
        }
        UpdateMode::Reset => {
            for path in &all_paths {
                let old_spec = old_map.get(*path).copied();
                let target_spec = target_map.get(*path).copied();
                let was_unmerged = unmerged_set.contains(*path);
                if target_spec.is_some_and(|s| is_gitlink_mode(s.mode)) {
                    continue;
                }
                match (old_spec, target_spec) {
                    (Some(old), Some(target))
                        if !was_unmerged && old.hash == target.hash && old.mode == target.mode =>
                    {
                        if target.skip_worktree {
                            continue;
                        }
                        if worktree_needs_reset_rewrite(
                            root_fd,
                            Path::new(path),
                            old_index.get(path, 0),
                            old_index_mtime,
                            &target,
                        )? {
                            stats.record_stat(path);
                            stats.changed_only += 1;
                            to_write_specs.push(((*path).to_string(), target));
                        }
                    }
                    (_, Some(target)) => {
                        if target.skip_worktree
                            && old_spec.is_some_and(|old| {
                                old.hash == target.hash && old.mode == target.mode
                            })
                        {
                            continue;
                        }
                        stats.record_stat(path);
                        stats.changed_only += 1;
                        to_write_specs.push(((*path).to_string(), target));
                    }
                    (Some(_), None) => {
                        stats.record_stat(path);
                        stats.changed_only += 1;
                        to_delete.push((*path).to_string());
                    }
                    (None, None) if was_unmerged => {
                        stats.record_stat(path);
                        stats.changed_only += 1;
                        to_delete.push((*path).to_string());
                    }
                    (None, None) => {}
                }
            }
        }
    }

    // Reject case-colliding target/written paths BEFORE any worktree mutation
    // on Windows (`OBJ_CASE_INSENSITIVE`), covering both direct collisions
    // (`Readme` vs `README`) and file/directory ancestor collisions (`dir` vs `Dir/a`).
    #[cfg(windows)]
    {
        if let Err(msg) = validate_case_insensitive_plan_collisions(
            target_map
                .keys()
                .map(String::as_str)
                .chain(to_write_specs.iter().map(|(path, _)| path.as_str())),
        ) {
            return Err(
                CliError::fatal(format!("read-tree -u refused due to {msg}"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_exit_code(128),
            );
        }
    }

    // Preflight target blobs via header-only existence/type probes (never
    // buffering every blob body in RAM up front) so missing, mistyped, or
    // oversized non-loose blobs still fail atomically before any filesystem mutation.
    let mut to_write = Vec::with_capacity(to_write_specs.len());
    let mut non_loose_specs: Vec<(String, EntrySpec)> = Vec::new();
    for (path, spec) in to_write_specs {
        if !is_symlink_mode(spec.mode) {
            match storage.can_stream_loose_blob(&spec.hash) {
                Ok(true) => {
                    // Local loose blob header already verified as `blob` and
                    // will stream in O(1) RAM via `LooseBlobVerifyingReader`.
                    to_write.push(WorktreeWriteOp {
                        path,
                        oid: spec.hash,
                        mode: spec.mode,
                    });
                    continue;
                }
                Ok(false) => {}
                Err(err) => {
                    return Err(CliError::fatal(format!(
                        "failed to load blob {} for '{path}': {err}",
                        spec.hash
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
            }
        }
        non_loose_specs.push((path, spec));
    }

    if !non_loose_specs.is_empty() {
        let unique_oids: Vec<ObjectHash> = non_loose_specs
            .iter()
            .map(|(_, spec)| spec.hash)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let probed = storage.get_object_types_bounded_many(&unique_oids).ok();

        for (path, spec) in non_loose_specs {
            let size_limit = if is_symlink_mode(spec.mode) {
                MAX_SYMLINK_TARGET_BYTES
            } else {
                max_non_loose_blob_bytes
            };
            let already_size_verified =
                match probed.as_ref().and_then(|found| found.get(&spec.hash)) {
                    Some(ObjectType::Blob) => false,
                    Some(actual) => {
                        return Err(CliError::fatal(format!(
                        "failed to load blob {} for '{path}': expected blob object, found {actual}",
                        spec.hash
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                    }
                    None => storage
                        .preflight_blob_header(&spec.hash, &path, size_limit)
                        .map_err(|err| err.with_exit_code(128))?,
                };
            if !already_size_verified {
                storage.preflight_non_loose_blob_size(&spec.hash, &path, size_limit)?;
            }
            to_write.push(WorktreeWriteOp {
                path,
                oid: spec.hash,
                mode: spec.mode,
            });
        }
    }

    to_delete.sort();
    to_write.sort_by(|a, b| a.path.cmp(&b.path));

    let plan = WorktreeUpdatePlan {
        to_delete,
        to_write,
        stats,
    };

    #[cfg(not(unix))]
    validate_platform_symlink_support(root_fd, &plan)?;

    Ok(plan)
}

fn raw_lstat_system_time(secs: i64, nanos: i64) -> std::time::SystemTime {
    if secs < 0 {
        return std::time::UNIX_EPOCH;
    }
    let subsec = u32::try_from(nanos)
        .ok()
        .filter(|n| *n < 1_000_000_000)
        .unwrap_or(0);
    std::time::UNIX_EPOCH + std::time::Duration::new(secs as u64, subsec)
}

fn worktree_needs_reset_rewrite(
    root_fd: &fs::File,
    rel: &Path,
    old_entry: Option<&IndexEntry>,
    old_index_mtime: Option<std::time::SystemTime>,
    target: &EntrySpec,
) -> CliResult<bool> {
    let lstat = match beneath::lstat_beneath(root_fd, rel) {
        Ok(stat) => stat,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || beneath::is_beneath_reparse_or_escape_error(&err) =>
        {
            return Ok(true);
        }
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to inspect worktree path '{}': {err}",
                rel.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    if is_symlink_mode(target.mode) {
        if !lstat.is_symlink {
            return Ok(true);
        }
        let target_bytes = beneath::read_symlink_beneath(root_fd, rel).map_err(|err| {
            CliError::fatal(format!("failed to read symlink '{}': {err}", rel.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let on_disk_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &target_bytes);
        return Ok(on_disk_oid != target.hash);
    }

    if lstat.is_symlink || !lstat.is_file {
        return Ok(true);
    }

    #[cfg(unix)]
    {
        let on_disk_exec = (lstat.mode & 0o111) != 0;
        if on_disk_exec != is_executable_mode(target.mode) {
            return Ok(true);
        }
    }

    if let Some(entry) = old_entry
        && !crate::utils::stat_diff::index_entry_stat_differs(
            entry,
            raw_lstat_system_time(lstat.ctime_sec, lstat.ctime_nsec),
            raw_lstat_system_time(lstat.mtime_sec, lstat.mtime_nsec),
            lstat.len,
            old_index_mtime,
        )
    {
        return Ok(false);
    }

    match stream_hash_regular_file_beneath(root_fd, rel) {
        Ok(Some(on_disk_oid)) => Ok(on_disk_oid != target.hash),
        Ok(None) => Ok(true),
        Err(err) => Err(CliError::fatal(format!(
            "failed to read worktree file '{}': {err}",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn worktree_matches_entry(root_fd: &fs::File, rel: &Path, spec: &EntrySpec) -> CliResult<bool> {
    let lstat = match beneath::lstat_beneath(root_fd, rel) {
        Ok(stat) => stat,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || beneath::is_beneath_reparse_or_escape_error(&err) =>
        {
            return Ok(false);
        }
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to inspect worktree path '{}': {err}",
                rel.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    if is_symlink_mode(spec.mode) {
        if !lstat.is_symlink {
            return Ok(false);
        }
        let target_bytes = beneath::read_symlink_beneath(root_fd, rel).map_err(|err| {
            CliError::fatal(format!("failed to read symlink '{}': {err}", rel.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let on_disk_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &target_bytes);
        return Ok(on_disk_oid == spec.hash);
    }

    if lstat.is_symlink || !lstat.is_file {
        return Ok(false);
    }

    #[cfg(unix)]
    {
        let on_disk_exec = (lstat.mode & 0o111) != 0;
        if on_disk_exec != is_executable_mode(spec.mode) {
            return Ok(false);
        }
    }

    match stream_hash_regular_file_beneath(root_fd, rel) {
        Ok(Some(on_disk_oid)) => Ok(on_disk_oid == spec.hash),
        Ok(None) => Ok(false),
        Err(err) => Err(CliError::fatal(format!(
            "failed to read worktree file '{}': {err}",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

/// Streaming Git object hasher supporting SHA-1, SHA-256, and BLAKE3 with O(1) RAM.
struct StreamingObjectHasher {
    inner: StreamingObjectHasherInner,
}

enum StreamingObjectHasherInner {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Blake3(git_internal::utils::HashAlgorithm),
}

impl StreamingObjectHasher {
    fn new(kind: HashKind, obj_type: ObjectType, len: u64) -> io::Result<Self> {
        let type_bytes = obj_type
            .to_data()
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        let mut header = Vec::with_capacity(type_bytes.len() + 24);
        header.extend_from_slice(&type_bytes);
        header.push(b' ');
        header.extend_from_slice(len.to_string().as_bytes());
        header.push(0);

        let mut hasher = Self {
            inner: match kind {
                HashKind::Sha1 => StreamingObjectHasherInner::Sha1(sha1::Digest::new()),
                HashKind::Sha256 => StreamingObjectHasherInner::Sha256(sha2::Digest::new()),
                HashKind::Blake3 => StreamingObjectHasherInner::Blake3(
                    git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Blake3),
                ),
            },
        };
        hasher.update(&header);
        Ok(hasher)
    }

    fn update(&mut self, bytes: &[u8]) {
        match &mut self.inner {
            StreamingObjectHasherInner::Sha1(h) => sha1::Digest::update(h, bytes),
            StreamingObjectHasherInner::Sha256(h) => sha2::Digest::update(h, bytes),
            StreamingObjectHasherInner::Blake3(h) => h.update(bytes),
        }
    }

    fn finalize(self) -> ObjectHash {
        match self.inner {
            StreamingObjectHasherInner::Sha1(h) => {
                ObjectHash::Sha1(sha1::Digest::finalize(h).into())
            }
            StreamingObjectHasherInner::Sha256(h) => {
                ObjectHash::Sha256(sha2::Digest::finalize(h).into())
            }
            StreamingObjectHasherInner::Blake3(h) => h.finalize_object_hash(),
        }
    }
}

fn stream_copy_bounded_buf<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    let mut total: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                writer.write_all(&buf[..n])?;
                total = total.saturating_add(n as u64);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Stream-hash a regular file strictly beneath `root_fd` in fixed 64 KiB chunks.
/// Returns `Ok(None)` if the file's size drifted concurrently while reading.
fn stream_hash_regular_file_beneath(
    root_fd: &fs::File,
    rel: &Path,
) -> io::Result<Option<ObjectHash>> {
    let mut file = beneath::open_file_beneath_blocking(root_fd, rel)?;
    let declared_len = file.metadata()?.len();
    let mut hasher = StreamingObjectHasher::new(get_hash_kind(), ObjectType::Blob, declared_len)?;
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    let mut total: u64 = 0;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n as u64);
                if total > declared_len {
                    return Ok(None);
                }
                hasher.update(&buf[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    if total != declared_len {
        return Ok(None);
    }
    Ok(Some(hasher.finalize()))
}

fn has_untracked_collision(
    root_fd: &fs::File,
    rel: &Path,
    removed_tracked: &BTreeSet<PathBuf>,
) -> CliResult<bool> {
    // Check ancestors: a file or symlink at an ancestor is a collision unless
    // that exact ancestor is a tracked entry being removed.
    let mut ancestor = PathBuf::new();
    let components: Vec<OsString> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    for part in components.iter().take(components.len().saturating_sub(1)) {
        ancestor.push(part);
        match beneath::lstat_beneath(root_fd, &ancestor) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {}
            Ok(_) => {
                if !removed_tracked.contains(&ancestor) {
                    return Ok(true);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => return Ok(true),
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect ancestor '{}': {err}",
                    ancestor.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    // Check target path itself: any existing entry (file, symlink, or dir)
    // collides unless it's a directory whose descendants are all being removed.
    match beneath::lstat_beneath(root_fd, rel) {
        Ok(stat) if stat.is_dir && !stat.is_symlink => {
            // Check whether every descendant inside `rel` is in `removed_tracked`.
            Ok(dir_has_entry_not_in(root_fd, rel, removed_tracked)?)
        }
        Ok(_) => Ok(true),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => Ok(true),
        Err(err) => Err(CliError::fatal(format!(
            "failed to inspect target '{}': {err}",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn dir_has_entry_not_in(
    root_fd: &fs::File,
    dir_rel: &Path,
    removed_tracked: &BTreeSet<PathBuf>,
) -> CliResult<bool> {
    let start_fd = beneath::open_beneath(root_fd, dir_rel).map_err(|err| {
        CliError::fatal(format!(
            "failed to open directory '{}': {err}",
            dir_rel.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut stack: Vec<(fs::File, PathBuf, usize)> = vec![(start_fd, dir_rel.to_path_buf(), 0)];
    while let Some((dir_fd, cur_rel, depth)) = stack.pop() {
        let iter_fd = beneath::open_beneath(&dir_fd, Path::new(".")).map_err(|err| {
            CliError::fatal(format!(
                "failed to pin directory '{}': {err}",
                cur_rel.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let iter = beneath::read_dir_fd(iter_fd).map_err(|err| {
            CliError::fatal(format!(
                "failed to read directory '{}': {err}",
                cur_rel.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        for entry_res in iter {
            let entry = entry_res.map_err(|err| {
                CliError::fatal(format!(
                    "failed to enumerate directory '{}': {err}",
                    cur_rel.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let child_rel = cur_rel.join(&entry.name);
            let child_stat =
                beneath::lstat_beneath(&dir_fd, Path::new(&entry.name)).map_err(|err| {
                    CliError::fatal(format!(
                        "failed to inspect '{}': {err}",
                        child_rel.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            if child_stat.is_dir && !child_stat.is_symlink {
                let next_depth = depth.saturating_add(1);
                if next_depth > MAX_WORKTREE_SNAPSHOT_DEPTH {
                    return Err(CliError::fatal(format!(
                        "directory '{}' exceeds maximum inspection depth ({MAX_WORKTREE_SNAPSHOT_DEPTH})",
                        child_rel.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
                let child_fd =
                    beneath::open_beneath(&dir_fd, Path::new(&entry.name)).map_err(|err| {
                        CliError::fatal(format!(
                            "failed to open directory '{}': {err}",
                            child_rel.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                stack.push((child_fd, child_rel, next_depth));
            } else if !removed_tracked.contains(&child_rel) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn split_rel_parent_leaf(rel: &Path) -> io::Result<(Option<PathBuf>, OsString)> {
    if rel.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("worktree path must be relative: '{}'", rel.display()),
        ));
    }
    let mut parts: Vec<OsString> = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe relative worktree path '{}'", rel.display()),
                ));
            }
        }
    }
    let leaf = parts.pop().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("empty relative worktree path '{}'", rel.display()),
        )
    })?;
    let parent = if parts.is_empty() {
        None
    } else {
        let mut p = PathBuf::new();
        for part in parts {
            p.push(part);
        }
        Some(p)
    };
    Ok((parent, leaf))
}

fn read_dir_entry_names_pinned(dir_fd: &fs::File, max_entries: usize) -> io::Result<Vec<OsString>> {
    let iter_fd = beneath::open_beneath(dir_fd, Path::new("."))?;
    let mut names = Vec::new();
    for entry_res in beneath::read_dir_fd(iter_fd)? {
        let entry = entry_res?;
        if names.len() >= max_entries {
            return Err(io::Error::other(format!(
                "worktree rollback snapshot exceeded maximum entry limit ({max_entries})"
            )));
        }
        names.push(entry.name);
    }
    // Sort descending so popping from the end visits entries in ascending order.
    names.sort_by(|a, b| b.cmp(a));
    Ok(names)
}

/// Iteratively snapshot `leaf` inside a pinned `parent_fd` into `spool`'s
/// private `0o700` temporary directory, enforcing depth and entry-count bounds
/// and never holding regular-file bodies in RAM.
fn snapshot_fs_node_in_dir(
    parent_fd: &fs::File,
    leaf: &OsStr,
    spool: &mut WorktreeRollbackSpool,
) -> io::Result<FsNodeSnapshot> {
    let stat = match beneath::lstat_beneath(parent_fd, Path::new(leaf)) {
        Ok(stat) => stat,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(FsNodeSnapshot::Missing);
        }
        Err(err) => return Err(err),
    };
    spool.charge_entry()?;
    if stat.is_symlink {
        let target = beneath::read_symlink_beneath(parent_fd, Path::new(leaf))?;
        return Ok(FsNodeSnapshot::Symlink { target });
    }
    if !stat.is_dir {
        let mut src = beneath::open_file_beneath_blocking(parent_fd, Path::new(leaf))?;
        let spool_path = spool.spool_regular_file(&mut src)?;
        return Ok(FsNodeSnapshot::RegularFile {
            spool_path,
            #[cfg(unix)]
            mode: stat.mode & 0o7777,
        });
    }

    struct SnapshotDirFrame {
        name: Option<OsString>,
        dir_fd: fs::File,
        pending: Vec<OsString>,
        #[cfg(unix)]
        mode: u32,
        children: BTreeMap<OsString, FsNodeSnapshot>,
    }

    let root_dir_fd = beneath::open_beneath(parent_fd, Path::new(leaf))?;
    let root_pending = read_dir_entry_names_pinned(&root_dir_fd, spool.remaining_entries())?;
    let mut queued_pending = root_pending.len();
    let mut stack: Vec<SnapshotDirFrame> = vec![SnapshotDirFrame {
        name: None,
        dir_fd: root_dir_fd,
        pending: root_pending,
        #[cfg(unix)]
        mode: stat.mode & 0o7777,
        children: BTreeMap::new(),
    }];

    while !stack.is_empty() {
        let current_depth = stack.len();
        let next_child = stack.last_mut().and_then(|frame| frame.pending.pop());
        if let Some(child_name) = next_child {
            queued_pending = queued_pending.saturating_sub(1);
            spool.charge_entry()?;
            let child_stat = {
                let Some(frame) = stack.last() else {
                    break;
                };
                beneath::lstat_beneath(&frame.dir_fd, Path::new(&child_name))?
            };
            if child_stat.is_symlink {
                let target = {
                    let Some(frame) = stack.last() else {
                        break;
                    };
                    beneath::read_symlink_beneath(&frame.dir_fd, Path::new(&child_name))?
                };
                if let Some(frame) = stack.last_mut() {
                    frame
                        .children
                        .insert(child_name, FsNodeSnapshot::Symlink { target });
                }
            } else if child_stat.is_dir {
                if current_depth > spool.max_depth {
                    return Err(io::Error::other(format!(
                        "worktree rollback snapshot exceeded maximum directory depth ({})",
                        spool.max_depth
                    )));
                }
                let child_fd = {
                    let Some(frame) = stack.last() else {
                        break;
                    };
                    beneath::open_beneath(&frame.dir_fd, Path::new(&child_name))?
                };
                let child_budget = spool.remaining_entries().saturating_sub(queued_pending);
                let child_pending = read_dir_entry_names_pinned(&child_fd, child_budget)?;
                queued_pending = queued_pending.saturating_add(child_pending.len());
                stack.push(SnapshotDirFrame {
                    name: Some(child_name),
                    dir_fd: child_fd,
                    pending: child_pending,
                    #[cfg(unix)]
                    mode: child_stat.mode & 0o7777,
                    children: BTreeMap::new(),
                });
            } else {
                let mut src = {
                    let Some(frame) = stack.last() else {
                        break;
                    };
                    beneath::open_file_beneath_blocking(&frame.dir_fd, Path::new(&child_name))?
                };
                let spool_path = spool.spool_regular_file(&mut src)?;
                if let Some(frame) = stack.last_mut() {
                    frame.children.insert(
                        child_name,
                        FsNodeSnapshot::RegularFile {
                            spool_path,
                            #[cfg(unix)]
                            mode: child_stat.mode & 0o7777,
                        },
                    );
                }
            }
        } else if let Some(finished) = stack.pop() {
            let node = FsNodeSnapshot::Directory {
                #[cfg(unix)]
                mode: finished.mode,
                children: finished.children,
            };
            if let (Some(parent_frame), Some(name)) = (stack.last_mut(), finished.name) {
                parent_frame.children.insert(name, node);
            } else {
                return Ok(node);
            }
        }
    }

    Err(io::Error::other(
        "worktree snapshot frame stack terminated unexpectedly",
    ))
}

fn snapshot_fs_node_beneath(
    root_fd: &fs::File,
    rel: &Path,
    spool: &mut WorktreeRollbackSpool,
) -> io::Result<FsNodeSnapshot> {
    let (parent, leaf) = split_rel_parent_leaf(rel)?;
    let parent_fd = match parent {
        Some(parent) => match beneath::open_beneath(root_fd, &parent) {
            Ok(fd) => fd,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(FsNodeSnapshot::Missing);
            }
            Err(err) => return Err(err),
        },
        None => beneath::open_beneath(root_fd, Path::new("."))?,
    };
    snapshot_fs_node_in_dir(&parent_fd, &leaf, spool)
}

fn capture_worktree_rollback_state(
    root_fd: &fs::File,
    spool_parent: &Path,
    plan: &WorktreeUpdatePlan,
) -> io::Result<WorktreeRollbackState> {
    capture_worktree_rollback_state_with_limits(
        root_fd,
        spool_parent,
        plan,
        MAX_WORKTREE_SNAPSHOT_ENTRIES,
        MAX_WORKTREE_SNAPSHOT_DEPTH,
    )
}

fn capture_worktree_rollback_state_with_limits(
    root_fd: &fs::File,
    spool_parent: &Path,
    plan: &WorktreeUpdatePlan,
    max_entries: usize,
    max_depth: usize,
) -> io::Result<WorktreeRollbackState> {
    let mut spool =
        WorktreeRollbackSpool::with_limits(spool_parent.to_path_buf(), max_entries, max_depth);
    let mut nodes: BTreeMap<PathBuf, FsNodeSnapshot> = BTreeMap::new();
    let mut preserved_dirs: BTreeMap<PathBuf, u32> = BTreeMap::new();
    let mut created_dirs: BTreeSet<PathBuf> = BTreeSet::new();

    // Snapshot paths to be deleted and their pre-existing ancestor directories.
    for path_str in &plan.to_delete {
        let rel = PathBuf::from(path_str);
        record_ancestors_for_delete(root_fd, &rel, &mut preserved_dirs)?;
        if let std::collections::btree_map::Entry::Vacant(entry) = nodes.entry(rel) {
            let snap = snapshot_fs_node_beneath(root_fd, entry.key(), &mut spool)?;
            entry.insert(snap);
        }
    }

    // Snapshot paths to be written, plus any ancestor file/symlink that will
    // be replaced by a directory and any missing ancestor dirs to be created.
    for op in &plan.to_write {
        let rel = PathBuf::from(&op.path);
        let blocked_by_non_dir_ancestor = record_ancestors_for_write(
            root_fd,
            &rel,
            &mut nodes,
            &mut preserved_dirs,
            &mut created_dirs,
            &mut spool,
        )?;
        if blocked_by_non_dir_ancestor {
            // The ancestor itself is already snapshotted as a file/symlink;
            // `rel` did not exist independently before the write.
            nodes.entry(rel).or_insert(FsNodeSnapshot::Missing);
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(entry) = nodes.entry(rel) {
            let snap = snapshot_fs_node_beneath(root_fd, entry.key(), &mut spool)?;
            entry.insert(snap);
        }
    }

    Ok(WorktreeRollbackState {
        _spool_dir: spool.into_temp_dir(),
        nodes,
        preserved_dirs,
        created_dirs,
    })
}

fn record_ancestors_for_delete(
    root_fd: &fs::File,
    rel: &Path,
    preserved_dirs: &mut BTreeMap<PathBuf, u32>,
) -> io::Result<()> {
    let parts: Vec<OsString> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    let mut current_dir = beneath::open_beneath(root_fd, Path::new("."))?;
    let mut cursor = PathBuf::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        cursor.push(part);
        match beneath::lstat_beneath(&current_dir, Path::new(part)) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {
                #[cfg(unix)]
                let mode = stat.mode & 0o7777;
                #[cfg(not(unix))]
                let mode = 0o755;
                preserved_dirs.entry(cursor.clone()).or_insert(mode);
                current_dir = beneath::open_beneath(&current_dir, Path::new(part))?;
            }
            Ok(_) => break,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                break;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Inspects ancestors of a path to be written strictly relative to pinned
/// directory descriptors. Returns `true` if an existing non-directory (file or
/// symlink) ancestor was encountered and snapshotted.
fn record_ancestors_for_write(
    root_fd: &fs::File,
    rel: &Path,
    nodes: &mut BTreeMap<PathBuf, FsNodeSnapshot>,
    preserved_dirs: &mut BTreeMap<PathBuf, u32>,
    created_dirs: &mut BTreeSet<PathBuf>,
    spool: &mut WorktreeRollbackSpool,
) -> io::Result<bool> {
    let parts: Vec<OsString> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect();
    let mut current_dir = beneath::open_beneath(root_fd, Path::new("."))?;
    let mut cursor = PathBuf::new();
    let mut blocked = false;
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        cursor.push(part);
        if blocked {
            created_dirs.insert(cursor.clone());
            continue;
        }
        match beneath::lstat_beneath(&current_dir, Path::new(part)) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {
                #[cfg(unix)]
                let mode = stat.mode & 0o7777;
                #[cfg(not(unix))]
                let mode = 0o755;
                preserved_dirs.entry(cursor.clone()).or_insert(mode);
                current_dir = beneath::open_beneath(&current_dir, Path::new(part))?;
            }
            Ok(_) => {
                // Existing file or symlink blocking directory creation:
                // snapshot it relative to `current_dir` so rollback removes the
                // new dir and restores it.
                if !nodes.contains_key(&cursor) {
                    let snap = snapshot_fs_node_in_dir(&current_dir, part, spool)?;
                    nodes.insert(cursor.clone(), snap);
                }
                created_dirs.insert(cursor.clone());
                blocked = true;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                created_dirs.insert(cursor.clone());
                blocked = true;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(blocked)
}

#[cfg(unix)]
fn component_cstring(name: &OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "worktree path component contains interior NUL",
        )
    })
}

/// Unlink a single non-directory entry (regular file, symlink, etc.) strictly
/// inside a pinned directory descriptor without following any symlink.
fn unlink_non_dir_in_dir(dir_fd: &fs::File, name: &OsStr) -> io::Result<()> {
    let stat = match beneath::lstat_beneath(dir_fd, Path::new(name)) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if stat.is_dir && !stat.is_symlink {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "expected file or symlink, found directory '{}'",
                name.to_string_lossy()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let c_name = component_cstring(name)?;
        // SAFETY: `dir_fd` is a verified pinned directory descriptor beneath `root_fd`,
        // and `c_name` is a single NUL-terminated component name. `unlinkat(..., 0)`
        // never follows symlinks.
        let rc = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            return Err(err);
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        beneath::remove_regular_file_beneath(dir_fd, Path::new(name))
    }
}

fn unlink_file_or_symlink_beneath(root_fd: &fs::File, rel: &Path) -> io::Result<()> {
    let (parent, leaf) = split_rel_parent_leaf(rel)?;
    let parent_fd = match parent {
        Some(parent) => match beneath::open_beneath(root_fd, &parent) {
            Ok(fd) => fd,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        },
        None => beneath::open_beneath(root_fd, Path::new("."))?,
    };
    unlink_non_dir_in_dir(&parent_fd, &leaf)
}

/// Create a single child directory strictly inside a pinned directory
/// descriptor without following symlinks.
fn mkdir_in_dir(dir_fd: &fs::File, name: &OsStr) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let c_name = component_cstring(name)?;
        // SAFETY: `dir_fd` is a verified pinned directory descriptor beneath `root_fd`
        // and `c_name` is a single-component CString. `mkdirat` never follows symlinks.
        let rc = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0o777) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            mem::size_of,
            os::windows::{ffi::OsStrExt, io::AsRawHandle},
            ptr,
        };

        use windows_sys::{
            Wdk::{
                Foundation::OBJECT_ATTRIBUTES,
                Storage::FileSystem::{
                    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
                    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
                },
            },
            Win32::{
                Foundation::{
                    CloseHandle, HANDLE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
                    RtlNtStatusToDosError, STATUS_OBJECT_NAME_COLLISION, UNICODE_STRING,
                },
                Storage::FileSystem::{
                    FILE_ATTRIBUTE_DIRECTORY, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
                    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
                },
                System::IO::IO_STATUS_BLOCK,
            },
        };

        let utf16: Vec<u16> = name.encode_wide().collect();
        let byte_len = u16::try_from(utf16.len().saturating_mul(2))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "directory name too long"))?;
        let mut unicode = UNICODE_STRING {
            Length: byte_len,
            MaximumLength: byte_len,
            Buffer: utf16.as_ptr().cast_mut(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: dir_fd.as_raw_handle() as HANDLE,
            ObjectName: &mut unicode,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            SecurityDescriptor: ptr::null(),
            SecurityQualityOfService: ptr::null(),
        };
        let mut iosb = IO_STATUS_BLOCK::default();
        let mut handle: HANDLE = ptr::null_mut();
        // SAFETY: all pointers reference valid stack structures for the call duration.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attrs,
                &mut iosb,
                ptr::null(),
                FILE_ATTRIBUTE_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_CREATE,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        };
        if status < 0 {
            if status == STATUS_OBJECT_NAME_COLLISION {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "directory already exists",
                ));
            }
            let win32 = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(win32 as i32));
        }
        if !handle.is_null() {
            unsafe {
                CloseHandle(handle);
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dir_fd, name);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "beneath directory creation unsupported on this platform",
        ))
    }
}

/// Apply Unix permission bits to an already-pinned directory descriptor.
#[cfg(unix)]
fn fchmod_dir_beneath(root_fd: &fs::File, dir_rel: &Path, mode: u32) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let dir_fd = beneath::open_beneath(root_fd, dir_rel)?;
    // SAFETY: `dir_fd` is a verified pinned directory descriptor beneath `root_fd`.
    let rc = unsafe { libc::fchmod(dir_fd.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Iteratively remove a directory subtree (or file/symlink leaf) strictly
/// relative to a pinned parent directory descriptor, never following symlinks
/// and never re-resolving worktree pathnames.
fn remove_dir_tree_in_dir(parent_fd: &fs::File, name: &OsStr) -> io::Result<()> {
    let stat = match beneath::lstat_beneath(parent_fd, Path::new(name)) {
        Ok(stat) => stat,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if stat.is_symlink || !stat.is_dir {
        return unlink_non_dir_in_dir(parent_fd, name);
    }

    struct RemoveFrame {
        parent_fd: fs::File,
        name: OsString,
        dir_fd: fs::File,
        pending: Vec<OsString>,
    }

    let start_parent = beneath::open_beneath(parent_fd, Path::new("."))?;
    let start_dir = beneath::open_beneath(parent_fd, Path::new(name))?;
    let mut remaining_entries = MAX_WORKTREE_SNAPSHOT_ENTRIES;
    let start_pending = read_dir_entry_names_pinned(&start_dir, remaining_entries)?;
    remaining_entries = remaining_entries.saturating_sub(start_pending.len());
    let mut stack = vec![RemoveFrame {
        parent_fd: start_parent,
        name: name.to_os_string(),
        dir_fd: start_dir,
        pending: start_pending,
    }];

    while !stack.is_empty() {
        let current_depth = stack.len();
        let next_child = stack.last_mut().and_then(|frame| frame.pending.pop());
        if let Some(child_name) = next_child {
            let child_stat = {
                let Some(frame) = stack.last() else {
                    break;
                };
                match beneath::lstat_beneath(&frame.dir_fd, Path::new(&child_name)) {
                    Ok(stat) => stat,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(err),
                }
            };
            if child_stat.is_dir && !child_stat.is_symlink {
                if current_depth > MAX_WORKTREE_SNAPSHOT_DEPTH {
                    return Err(io::Error::other(format!(
                        "directory removal exceeded maximum depth ({MAX_WORKTREE_SNAPSHOT_DEPTH})"
                    )));
                }
                let (child_parent, child_dir) = {
                    let Some(frame) = stack.last() else {
                        break;
                    };
                    (
                        beneath::open_beneath(&frame.dir_fd, Path::new("."))?,
                        beneath::open_beneath(&frame.dir_fd, Path::new(&child_name))?,
                    )
                };
                let child_pending = read_dir_entry_names_pinned(&child_dir, remaining_entries)?;
                remaining_entries = remaining_entries.saturating_sub(child_pending.len());
                stack.push(RemoveFrame {
                    parent_fd: child_parent,
                    name: child_name,
                    dir_fd: child_dir,
                    pending: child_pending,
                });
            } else if let Some(frame) = stack.last() {
                unlink_non_dir_in_dir(&frame.dir_fd, &child_name)?;
            }
        } else if let Some(finished) = stack.pop() {
            // Drop the child handle before unlinking it from its parent directory.
            let RemoveFrame {
                parent_fd,
                name,
                dir_fd,
                ..
            } = finished;
            drop(dir_fd);
            beneath::remove_empty_dir_beneath(&parent_fd, Path::new(&name))?;
        }
    }

    Ok(())
}

fn remove_dir_tree_beneath(root_fd: &fs::File, dir_rel: &Path) -> io::Result<()> {
    let (parent, leaf) = split_rel_parent_leaf(dir_rel)?;
    let parent_fd = match parent {
        Some(parent) => match beneath::open_beneath(root_fd, &parent) {
            Ok(fd) => fd,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        },
        None => beneath::open_beneath(root_fd, Path::new("."))?,
    };
    remove_dir_tree_in_dir(&parent_fd, &leaf)
}

fn prune_empty_parents_beneath(root_fd: &fs::File, rel: &Path) {
    let mut current = rel.parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() {
            break;
        }
        if beneath::remove_empty_dir_beneath(root_fd, dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

/// Ensure every component of `dir_rel` exists as a real directory strictly
/// beneath `root_fd`, replacing blocking files or symlinks via `unlinkat` +
/// `mkdirat` + no-follow `open_beneath`, and return the pinned directory fd
/// for `dir_rel`.
fn ensure_dir_chain_beneath(root_fd: &fs::File, dir_rel: &Path) -> io::Result<fs::File> {
    let mut current_dir = beneath::open_beneath(root_fd, Path::new("."))?;
    for component in dir_rel.components() {
        let part = match component {
            Component::CurDir => continue,
            Component::Normal(part) => part,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe directory path '{}'", dir_rel.display()),
                ));
            }
        };
        match beneath::lstat_beneath(&current_dir, Path::new(part)) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {
                current_dir = beneath::open_beneath(&current_dir, Path::new(part))?;
            }
            Ok(_) => {
                // Replace blocking file or symlink without following it.
                unlink_non_dir_in_dir(&current_dir, part)?;
                if let Err(err) = mkdir_in_dir(&current_dir, part)
                    && err.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(err);
                }
                current_dir = beneath::open_beneath(&current_dir, Path::new(part))?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Err(err) = mkdir_in_dir(&current_dir, part)
                    && err.kind() != io::ErrorKind::AlreadyExists
                {
                    return Err(err);
                }
                current_dir = beneath::open_beneath(&current_dir, Path::new(part))?;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(current_dir)
}

#[derive(Debug, Clone, Copy)]
enum RegularFileMode {
    /// Materializing a Git blob: `0o777` (executable) or `0o666` (regular),
    /// masked by the process umask at creation time (matching Git's `create_file`).
    UmaskAware {
        #[cfg(unix)]
        executable: bool,
    },
    /// Rollback restore: exact original Unix permission bits applied via `fchmod`.
    #[cfg(unix)]
    Exact(u32),
}

/// Atomically stream-write a regular file strictly inside a pinned `parent_fd`
/// using `openat(O_CREAT | O_EXCL | O_NOFOLLOW)` + bounded 64 KiB streaming
/// copy + optional `fchmod` + `renameat`, never re-resolving worktree paths
/// and failing closed on symlink/directory leaves.
fn write_regular_file_stream_atomic_in_dir<R: Read>(
    parent_fd: &fs::File,
    leaf: &OsStr,
    reader: &mut R,
    mode: RegularFileMode,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::fd::{AsRawFd, FromRawFd, RawFd},
            sync::atomic::{AtomicU64, Ordering},
        };

        static READ_TREE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        struct TempEntryInDirGuard {
            dir_fd: RawFd,
            name: CString,
            armed: bool,
        }

        impl Drop for TempEntryInDirGuard {
            fn drop(&mut self) {
                if self.armed {
                    // SAFETY: `dir_fd` borrows `parent_fd`, which strictly outlives
                    // this guard, and `name` is a single-component NUL-terminated CString.
                    unsafe {
                        libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                    }
                }
            }
        }

        let check_leaf = || -> io::Result<()> {
            match beneath::lstat_beneath(parent_fd, Path::new(leaf)) {
                Ok(meta) if meta.is_symlink => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing to follow symlink leaf '{}'",
                        leaf.to_string_lossy()
                    ),
                )),
                Ok(meta) if meta.is_dir => Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("target leaf '{}' is a directory", leaf.to_string_lossy()),
                )),
                Ok(meta) if !meta.is_file => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "target leaf '{}' is not a regular file",
                        leaf.to_string_lossy()
                    ),
                )),
                Ok(_) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        };
        check_leaf()?;

        let open_mode: libc::mode_t = match mode {
            RegularFileMode::UmaskAware { executable: true } => 0o777,
            RegularFileMode::UmaskAware { executable: false } => 0o666,
            RegularFileMode::Exact(_) => 0o600,
        };
        let c_leaf = component_cstring(leaf)?;
        let pid = std::process::id();
        let mut created: Option<(fs::File, CString)> = None;
        for _ in 0..64 {
            let seq = READ_TREE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".libra-read-tree-tmp-{pid}-{seq}");
            let c_tmp = CString::new(tmp_name).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "read-tree temp filename contains NUL",
                )
            })?;
            // SAFETY: `parent_fd` is a verified pinned directory descriptor beneath
            // `root_fd`, `c_tmp` is a single-component CString, and
            // `O_CREAT | O_EXCL | O_NOFOLLOW` creates a fresh regular file inside it.
            let raw_fd = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    c_tmp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    open_mode as libc::c_uint,
                )
            };
            if raw_fd >= 0 {
                // SAFETY: `raw_fd` is uniquely owned here.
                let file = unsafe { fs::File::from_raw_fd(raw_fd) };
                created = Some((file, c_tmp));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }

        let (mut tmp_file, c_tmp) = created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted temporary filename attempts in pinned directory",
            )
        })?;
        let mut guard = TempEntryInDirGuard {
            dir_fd: parent_fd.as_raw_fd(),
            name: c_tmp,
            armed: true,
        };

        stream_copy_bounded_buf(reader, &mut tmp_file)?;
        tmp_file.flush()?;
        if let RegularFileMode::Exact(exact_mode) = mode {
            // SAFETY: `tmp_file` is our exclusively owned staging descriptor.
            let rc = unsafe {
                libc::fchmod(tmp_file.as_raw_fd(), (exact_mode & 0o7777) as libc::mode_t)
            };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        drop(tmp_file);

        // Re-verify leaf before publication.
        check_leaf()?;

        // SAFETY: both names are single-component CStrings inside `parent_fd`.
        // `renameat` never follows a destination symlink.
        let rc = unsafe {
            libc::renameat(
                parent_fd.as_raw_fd(),
                guard.name.as_ptr(),
                parent_fd.as_raw_fd(),
                c_leaf.as_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        guard.armed = false;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            mem::{offset_of, size_of},
            os::windows::{
                ffi::OsStrExt,
                io::{AsRawHandle, FromRawHandle},
            },
            ptr,
            sync::atomic::{AtomicU64, Ordering},
        };

        use windows_sys::{
            Wdk::{
                Foundation::OBJECT_ATTRIBUTES,
                Storage::FileSystem::{
                    FILE_CREATE, FILE_DISPOSITION_DELETE,
                    FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFORMATION,
                    FILE_DISPOSITION_INFORMATION_EX, FILE_DISPOSITION_POSIX_SEMANTICS,
                    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
                    FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION,
                    FILE_RENAME_INFORMATION_0, FILE_RENAME_POSIX_SEMANTICS,
                    FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
                    FileDispositionInformation, FileDispositionInformationEx,
                    FileRenameInformation, FileRenameInformationEx, NtCreateFile,
                    NtSetInformationFile,
                },
            },
            Win32::{
                Foundation::{
                    GENERIC_WRITE, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
                    RtlNtStatusToDosError, STATUS_INVALID_INFO_CLASS, STATUS_INVALID_PARAMETER,
                    STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
                    STATUS_OBJECT_NAME_NOT_FOUND, STATUS_REPARSE_POINT_ENCOUNTERED, UNICODE_STRING,
                },
                Storage::FileSystem::{
                    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY,
                    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_READ_ATTRIBUTES,
                    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
                    GetFileInformationByHandle, GetFileType, SYNCHRONIZE,
                },
                System::IO::IO_STATUS_BLOCK,
            },
        };

        let _ = mode;
        static WINDOWS_STREAM_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        struct NtOpenSpec {
            desired_access: u32,
            file_attributes: u32,
            share_access: u32,
            create_disposition: u32,
            create_options: u32,
            obj_attributes: u32,
        }

        fn ntstatus_to_io_error(status: NTSTATUS) -> io::Error {
            if status == STATUS_OBJECT_NAME_COLLISION {
                return io::Error::new(io::ErrorKind::AlreadyExists, "object name collision");
            }
            if status == STATUS_OBJECT_NAME_NOT_FOUND {
                return io::Error::new(io::ErrorKind::NotFound, "object name not found");
            }
            if status == STATUS_REPARSE_POINT_ENCOUNTERED {
                return io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath operation encountered a reparse point",
                );
            }
            // SAFETY: `RtlNtStatusToDosError` converts any NTSTATUS to a Win32 error code.
            let win32 = unsafe { RtlNtStatusToDosError(status) };
            io::Error::from_raw_os_error(win32 as i32)
        }

        fn encode_nt_single_component(name: &OsStr) -> io::Result<(Vec<u16>, u16)> {
            let wide: Vec<u16> = name.encode_wide().collect();
            if wide.is_empty()
                || wide == [b'.' as u16]
                || wide == [b'.' as u16, b'.' as u16]
                || wide
                    .iter()
                    .any(|&u| u == 0 || u == b'\\' as u16 || u == b'/' as u16 || u == b':' as u16)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "worktree filename is not a single valid Windows component",
                ));
            }
            let byte_len = wide
                .len()
                .checked_mul(2)
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "worktree filename exceeds Windows UNICODE_STRING limit",
                    )
                })?;
            Ok((wide, byte_len))
        }

        fn handle_file_info(file: &fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
            // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain C struct.
            let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
            // SAFETY: `file` is a valid Windows handle and `info` is valid writable storage.
            let ok =
                unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(info)
        }

        fn nt_open_relative(
            parent: &fs::File,
            wide_name: &[u16],
            byte_len: u16,
            spec: NtOpenSpec,
        ) -> Result<fs::File, NTSTATUS> {
            let mut name_buf = wide_name.to_vec();
            let unicode = UNICODE_STRING {
                Length: byte_len,
                MaximumLength: byte_len,
                Buffer: name_buf.as_mut_ptr(),
            };
            let attrs = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: parent.as_raw_handle() as HANDLE,
                ObjectName: &unicode,
                Attributes: spec.obj_attributes,
                SecurityDescriptor: ptr::null(),
                SecurityQualityOfService: ptr::null(),
            };
            let mut iosb = IO_STATUS_BLOCK::default();
            let mut raw_handle: HANDLE = ptr::null_mut();
            // SAFETY: `parent` is a pinned directory handle; all pointers live across the call.
            let status = unsafe {
                NtCreateFile(
                    &mut raw_handle,
                    spec.desired_access,
                    &attrs,
                    &mut iosb,
                    ptr::null(),
                    spec.file_attributes,
                    spec.share_access,
                    spec.create_disposition,
                    spec.create_options,
                    ptr::null(),
                    0,
                )
            };
            if status < 0 {
                return Err(status);
            }
            // SAFETY: `raw_handle` is a newly created kernel handle exclusively owned here.
            Ok(unsafe { fs::File::from_raw_handle(raw_handle as _) })
        }

        fn delete_handle_posix_or_legacy(file: &fs::File) -> Result<(), NTSTATUS> {
            let disp_ex = FILE_DISPOSITION_INFORMATION_EX {
                Flags: FILE_DISPOSITION_DELETE
                    | FILE_DISPOSITION_POSIX_SEMANTICS
                    | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
            };
            let mut iosb = IO_STATUS_BLOCK::default();
            // SAFETY: `file` has `DELETE` access and `disp_ex` is valid.
            let status = unsafe {
                NtSetInformationFile(
                    file.as_raw_handle() as HANDLE,
                    &mut iosb,
                    (&disp_ex as *const FILE_DISPOSITION_INFORMATION_EX).cast(),
                    size_of::<FILE_DISPOSITION_INFORMATION_EX>() as u32,
                    FileDispositionInformationEx,
                )
            };
            if status >= 0 {
                return Ok(());
            }
            if status == STATUS_INVALID_INFO_CLASS
                || status == STATUS_INVALID_PARAMETER
                || status == STATUS_NOT_SUPPORTED
            {
                let disp = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
                let mut fallback_iosb = IO_STATUS_BLOCK::default();
                // SAFETY: `file` has `DELETE` access and `disp` is valid.
                let fallback_status = unsafe {
                    NtSetInformationFile(
                        file.as_raw_handle() as HANDLE,
                        &mut fallback_iosb,
                        (&disp as *const FILE_DISPOSITION_INFORMATION).cast(),
                        size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
                        FileDispositionInformation,
                    )
                };
                if fallback_status >= 0 {
                    return Ok(());
                }
                return Err(fallback_status);
            }
            Err(status)
        }

        fn rename_handle_relative(
            file: &fs::File,
            parent_dir: &fs::File,
            leaf_wide: &[u16],
            leaf_byte_len: u16,
        ) -> Result<(), NTSTATUS> {
            let file_name_bytes = u32::from(leaf_byte_len);
            let header_offset = offset_of!(FILE_RENAME_INFORMATION, FileName);
            let Some(total_bytes) = header_offset
                .checked_add(file_name_bytes as usize)
                .map(|n| n.max(size_of::<FILE_RENAME_INFORMATION>()))
            else {
                return Err(STATUS_INVALID_PARAMETER);
            };
            let Ok(total_bytes_u32) = u32::try_from(total_bytes) else {
                return Err(STATUS_INVALID_PARAMETER);
            };
            let mut aligned = vec![0usize; total_bytes.div_ceil(size_of::<usize>())];
            let base_ptr = aligned.as_mut_ptr().cast::<u8>();
            let mut iosb = IO_STATUS_BLOCK::default();

            // SAFETY: `aligned` is `usize`-aligned and sized for `FILE_RENAME_INFORMATION`
            // plus `leaf_wide`; both `file` and `parent_dir` remain live during the syscall.
            let status = unsafe {
                let info_ptr = base_ptr.cast::<FILE_RENAME_INFORMATION>();
                ptr::write(
                    info_ptr,
                    FILE_RENAME_INFORMATION {
                        Anonymous: FILE_RENAME_INFORMATION_0 {
                            Flags: FILE_RENAME_REPLACE_IF_EXISTS
                                | FILE_RENAME_POSIX_SEMANTICS
                                | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE,
                        },
                        RootDirectory: parent_dir.as_raw_handle() as HANDLE,
                        FileNameLength: file_name_bytes,
                        FileName: [0],
                    },
                );
                let name_dst = base_ptr.add(header_offset).cast::<u16>();
                ptr::copy_nonoverlapping(leaf_wide.as_ptr(), name_dst, leaf_wide.len());

                NtSetInformationFile(
                    file.as_raw_handle() as HANDLE,
                    &mut iosb,
                    base_ptr.cast(),
                    total_bytes_u32,
                    FileRenameInformationEx,
                )
            };
            if status >= 0 {
                return Ok(());
            }
            if status == STATUS_INVALID_INFO_CLASS
                || status == STATUS_INVALID_PARAMETER
                || status == STATUS_NOT_SUPPORTED
            {
                let mut fallback_iosb = IO_STATUS_BLOCK::default();
                // SAFETY: same aligned buffer and live handles; switches to legacy union field.
                let fallback_status = unsafe {
                    let info_ptr = base_ptr.cast::<FILE_RENAME_INFORMATION>();
                    (*info_ptr).Anonymous = FILE_RENAME_INFORMATION_0 {
                        ReplaceIfExists: true,
                    };
                    NtSetInformationFile(
                        file.as_raw_handle() as HANDLE,
                        &mut fallback_iosb,
                        base_ptr.cast(),
                        total_bytes_u32,
                        FileRenameInformation,
                    )
                };
                if fallback_status >= 0 {
                    return Ok(());
                }
                return Err(fallback_status);
            }
            Err(status)
        }

        struct TempHandleGuard {
            file: fs::File,
            published: bool,
        }

        impl Drop for TempHandleGuard {
            fn drop(&mut self) {
                if !self.published {
                    let _ = delete_handle_posix_or_legacy(&self.file);
                }
            }
        }

        // SAFETY: `GetFileType` only inspects the live handle.
        if unsafe { GetFileType(parent_fd.as_raw_handle() as HANDLE) } != FILE_TYPE_DISK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pinned parent handle must refer to a disk directory",
            ));
        }
        let parent_info = handle_file_info(parent_fd)?;
        if (parent_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to write beneath reparse point directory",
            ));
        }
        if (parent_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "pinned parent handle is not a directory",
            ));
        }

        let (leaf_wide, leaf_byte_len) = encode_nt_single_component(leaf)?;
        let check_leaf = || -> io::Result<()> {
            match nt_open_relative(
                parent_fd,
                &leaf_wide,
                leaf_byte_len,
                NtOpenSpec {
                    desired_access: FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    file_attributes: 0,
                    share_access: FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    create_disposition: FILE_OPEN,
                    create_options: FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                    obj_attributes: OBJ_CASE_INSENSITIVE,
                },
            ) {
                Ok(existing) => {
                    let info = handle_file_info(&existing)?;
                    drop(existing);
                    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing to follow symlink leaf '{}'",
                                leaf.to_string_lossy()
                            ),
                        ));
                    }
                    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::IsADirectory,
                            format!("target leaf '{}' is a directory", leaf.to_string_lossy()),
                        ));
                    }
                    Ok(())
                }
                Err(STATUS_OBJECT_NAME_NOT_FOUND) => Ok(()),
                Err(status) => Err(ntstatus_to_io_error(status)),
            }
        };
        check_leaf()?;

        let pid = std::process::id();
        let mut staged_file: Option<fs::File> = None;
        for _ in 0..64 {
            let seq = WINDOWS_STREAM_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".libra-read-tree-tmp-{pid}-{seq}");
            let (tmp_wide, tmp_byte_len) = encode_nt_single_component(OsStr::new(&tmp_name))?;
            match nt_open_relative(
                parent_fd,
                &tmp_wide,
                tmp_byte_len,
                NtOpenSpec {
                    desired_access: GENERIC_WRITE | DELETE | SYNCHRONIZE,
                    file_attributes: FILE_ATTRIBUTE_NORMAL,
                    share_access: FILE_SHARE_READ,
                    create_disposition: FILE_CREATE,
                    create_options: FILE_NON_DIRECTORY_FILE
                        | FILE_OPEN_REPARSE_POINT
                        | FILE_SYNCHRONOUS_IO_NONALERT,
                    obj_attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                },
            ) {
                Ok(file) => {
                    staged_file = Some(file);
                    break;
                }
                Err(STATUS_OBJECT_NAME_COLLISION) => continue,
                Err(status) => return Err(ntstatus_to_io_error(status)),
            }
        }
        let mut guard = TempHandleGuard {
            file: staged_file.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "exhausted temporary filename attempts in pinned directory",
                )
            })?,
            published: false,
        };

        // Stream directly in 64 KiB chunks into the handle-relative staging file
        // without buffering the full payload in memory.
        stream_copy_bounded_buf(reader, &mut guard.file)?;
        guard.file.flush()?;
        check_leaf()?;

        rename_handle_relative(&guard.file, parent_fd, &leaf_wide, leaf_byte_len)
            .map_err(ntstatus_to_io_error)?;
        guard.published = true;
        Ok(())
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (parent_fd, leaf, reader, mode);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "streaming descriptor-relative file writes require Unix or Windows",
        ))
    }
}

/// Streaming reader over a local loose Git blob file that decompresses and
/// cryptographically verifies the object's size and OID in O(1) RAM before EOF.
struct LooseBlobVerifyingReader {
    decoder: flate2::read::ZlibDecoder<fs::File>,
    hasher: Option<StreamingObjectHasher>,
    expected_oid: ObjectHash,
    declared_size: u64,
    bytes_read: u64,
    verified: bool,
}

impl LooseBlobVerifyingReader {
    fn open(loose_path: &Path, expected_oid: ObjectHash) -> io::Result<Option<Self>> {
        let file = match fs::File::open(loose_path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let mut decoder = flate2::read::ZlibDecoder::new(file);
        let mut header = Vec::with_capacity(32);
        let mut byte = [0u8; 1];
        loop {
            match decoder.read(&mut byte) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("truncated loose object header for {expected_oid}"),
                    ));
                }
                Ok(_) => {
                    if byte[0] == 0 {
                        break;
                    }
                    header.push(byte[0]);
                    if header.len() > 64 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("oversized loose object header for {expected_oid}"),
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        let header_str = std::str::from_utf8(&header).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-UTF-8 loose object header for {expected_oid}"),
            )
        })?;
        let Some((obj_type_str, size_str)) = header_str.split_once(' ') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed loose object header for {expected_oid}"),
            ));
        };
        if obj_type_str != "blob" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected blob object for {expected_oid}, found {obj_type_str}"),
            ));
        }
        let declared_size = size_str.parse::<u64>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid loose blob size for {expected_oid}"),
            )
        })?;
        let hasher =
            StreamingObjectHasher::new(expected_oid.kind(), ObjectType::Blob, declared_size)?;
        Ok(Some(Self {
            decoder,
            hasher: Some(hasher),
            expected_oid,
            declared_size,
            bytes_read: 0,
            verified: false,
        }))
    }
}

impl Read for LooseBlobVerifyingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.decoder.read(buf)?;
        if n == 0 {
            if !self.verified {
                if self.bytes_read != self.declared_size {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "loose blob {} truncated: expected {} bytes, got {}",
                            self.expected_oid, self.declared_size, self.bytes_read
                        ),
                    ));
                }
                if let Some(hasher) = self.hasher.take() {
                    let computed = hasher.finalize();
                    if computed != self.expected_oid {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "loose blob {} failed integrity check: hashes to {}",
                                self.expected_oid, computed
                            ),
                        ));
                    }
                }
                self.verified = true;
            }
            return Ok(0);
        }
        self.bytes_read = self.bytes_read.saturating_add(n as u64);
        if self.bytes_read > self.declared_size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "loose blob {} exceeded declared length ({} bytes)",
                    self.expected_oid, self.declared_size
                ),
            ));
        }
        if let Some(hasher) = self.hasher.as_mut() {
            hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn apply_worktree_plan(
    root_fd: &fs::File,
    plan: &mut WorktreeUpdatePlan,
    storage: &ReadTreeObjectStore,
) -> io::Result<()> {
    // Step 1: remove deleted paths and prune empty parent directories.
    for path_str in &plan.to_delete {
        let rel = Path::new(path_str);
        match beneath::lstat_beneath(root_fd, rel) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {}
            Ok(_) => {
                unlink_file_or_symlink_beneath(root_fd, rel)?;
                prune_empty_parents_beneath(root_fd, rel);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => return Err(err),
        }
    }

    // Step 2: materialize target entries in deterministic path order,
    // streaming one blob at a time strictly through pinned directory fds.
    for (applied_count, op) in plan.to_write.iter().enumerate() {
        check_debug_write_failpoint(&op.path, applied_count)?;
        plan.stats.record_blob_read(&op.path);

        let rel = Path::new(&op.path);
        let (parent, leaf) = split_rel_parent_leaf(rel)?;
        let parent_fd = match parent {
            Some(parent) => ensure_dir_chain_beneath(root_fd, &parent)?,
            None => beneath::open_beneath(root_fd, Path::new("."))?,
        };

        // If a directory (or symlink when target is non-symlink) sits at the
        // leaf, remove it strictly relative to `parent_fd`.
        match beneath::lstat_beneath(&parent_fd, Path::new(&leaf)) {
            Ok(stat) if stat.is_dir && !stat.is_symlink => {
                remove_dir_tree_in_dir(&parent_fd, &leaf)?;
            }
            Ok(stat) if stat.is_symlink && !is_symlink_mode(op.mode) => {
                unlink_non_dir_in_dir(&parent_fd, &leaf)?;
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        if is_symlink_mode(op.mode) {
            let (target_bytes, obj_type) = storage
                .get_typed_bounded(&op.oid, MAX_SYMLINK_TARGET_BYTES)
                .map_err(|err| {
                    io::Error::other(format!(
                        "failed to load symlink blob {} for '{}': {err}",
                        op.oid, op.path
                    ))
                })?;
            if obj_type != ObjectType::Blob {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "expected blob object for symlink '{}', found {obj_type}",
                        op.path
                    ),
                ));
            }
            beneath::create_symlink_beneath(&parent_fd, Path::new(&leaf), &target_bytes)?;
        } else {
            let mode = RegularFileMode::UmaskAware {
                #[cfg(unix)]
                executable: is_executable_mode(op.mode),
            };
            if let Some(mut loose_reader) = storage.open_loose_blob_stream(&op.oid)? {
                write_regular_file_stream_atomic_in_dir(
                    &parent_fd,
                    &leaf,
                    &mut loose_reader,
                    mode,
                )?;
            } else {
                // Packed/remote/alternate blob: enforce strict per-object memory
                // cap even if storage state changed since preflight, then drop
                // its buffer immediately after streaming to disk.
                let (bytes, obj_type) = storage
                    .get_typed_bounded(&op.oid, MAX_NON_LOOSE_BLOB_BYTES)
                    .map_err(|err| {
                        io::Error::other(format!(
                            "failed to load blob {} for '{}': {err}",
                            op.oid, op.path
                        ))
                    })?;
                if obj_type != ObjectType::Blob {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("expected blob object for '{}', found {obj_type}", op.path),
                    ));
                }
                let mut cursor = io::Cursor::new(bytes);
                write_regular_file_stream_atomic_in_dir(&parent_fd, &leaf, &mut cursor, mode)?;
            }
        }

        record_debug_applied_path(&op.path);
    }

    Ok(())
}

/// Iteratively restore `snap` at `rel` strictly through the pinned `root_fd`,
/// streaming regular files back from the private `0o700` spool directory and
/// applying directory permissions via `fchmod` on pinned directory descriptors.
fn restore_fs_node_beneath(
    root_fd: &fs::File,
    rel: &Path,
    snap: &FsNodeSnapshot,
    failures: &mut Vec<(PathBuf, String, String)>,
) {
    enum RestoreTask<'a> {
        Visit(PathBuf, &'a FsNodeSnapshot),
        #[cfg(unix)]
        ChmodDir(PathBuf, u32),
    }

    let mut stack: Vec<RestoreTask<'_>> = vec![RestoreTask::Visit(rel.to_path_buf(), snap)];

    while let Some(task) = stack.pop() {
        match task {
            #[cfg(unix)]
            RestoreTask::ChmodDir(dir_rel, mode) => {
                if let Err(err) = fchmod_dir_beneath(root_fd, &dir_rel, mode) {
                    failures.push((
                        dir_rel.clone(),
                        err.to_string(),
                        describe_residue(root_fd, &dir_rel),
                    ));
                }
            }
            RestoreTask::Visit(cur_rel, cur_snap) => {
                if let Err(err) = check_debug_restore_failpoint(&cur_rel) {
                    let residue = describe_residue(root_fd, &cur_rel);
                    failures.push((cur_rel, err.to_string(), residue));
                    continue;
                }

                match cur_snap {
                    FsNodeSnapshot::Missing => match beneath::lstat_beneath(root_fd, &cur_rel) {
                        Ok(stat) if stat.is_dir && !stat.is_symlink => {
                            if let Err(err) = remove_dir_tree_beneath(root_fd, &cur_rel) {
                                failures.push((
                                    cur_rel.clone(),
                                    err.to_string(),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                            }
                        }
                        Ok(_) => {
                            if let Err(err) = unlink_file_or_symlink_beneath(root_fd, &cur_rel) {
                                failures.push((
                                    cur_rel.clone(),
                                    err.to_string(),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                            }
                        }
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) => {}
                        Err(err) => {
                            failures.push((
                                cur_rel.clone(),
                                err.to_string(),
                                describe_residue(root_fd, &cur_rel),
                            ));
                        }
                    },
                    FsNodeSnapshot::RegularFile {
                        spool_path,
                        #[cfg(unix)]
                        mode,
                    } => {
                        let (parent, leaf) = match split_rel_parent_leaf(&cur_rel) {
                            Ok(parts) => parts,
                            Err(err) => {
                                failures.push((
                                    cur_rel.clone(),
                                    err.to_string(),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                                continue;
                            }
                        };
                        let parent_fd = match parent {
                            Some(parent) => match ensure_dir_chain_beneath(root_fd, &parent) {
                                Ok(fd) => fd,
                                Err(err) => {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            },
                            None => match beneath::open_beneath(root_fd, Path::new(".")) {
                                Ok(fd) => fd,
                                Err(err) => {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            },
                        };
                        match beneath::lstat_beneath(&parent_fd, Path::new(&leaf)) {
                            Ok(stat) if stat.is_dir && !stat.is_symlink => {
                                if let Err(err) = remove_dir_tree_in_dir(&parent_fd, &leaf) {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            }
                            Ok(stat) if stat.is_symlink => {
                                if let Err(err) = unlink_non_dir_in_dir(&parent_fd, &leaf) {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            }
                            Ok(_) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                            Err(err) => {
                                failures.push((
                                    cur_rel.clone(),
                                    err.to_string(),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                                continue;
                            }
                        }
                        let mut spool_file = match fs::File::open(spool_path) {
                            Ok(file) => file,
                            Err(err) => {
                                failures.push((
                                    cur_rel.clone(),
                                    format!("failed to open rollback spool file: {err}"),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                                continue;
                            }
                        };
                        #[cfg(unix)]
                        let restore_mode = RegularFileMode::Exact(*mode);
                        #[cfg(not(unix))]
                        let restore_mode = RegularFileMode::UmaskAware {
                            #[cfg(unix)]
                            executable: false,
                        };
                        if let Err(err) = write_regular_file_stream_atomic_in_dir(
                            &parent_fd,
                            &leaf,
                            &mut spool_file,
                            restore_mode,
                        ) {
                            failures.push((
                                cur_rel.clone(),
                                err.to_string(),
                                describe_residue(root_fd, &cur_rel),
                            ));
                        }
                    }
                    FsNodeSnapshot::Symlink { target } => {
                        let (parent, leaf) = match split_rel_parent_leaf(&cur_rel) {
                            Ok(parts) => parts,
                            Err(err) => {
                                failures.push((
                                    cur_rel.clone(),
                                    err.to_string(),
                                    describe_residue(root_fd, &cur_rel),
                                ));
                                continue;
                            }
                        };
                        let parent_fd = match parent {
                            Some(parent) => match ensure_dir_chain_beneath(root_fd, &parent) {
                                Ok(fd) => fd,
                                Err(err) => {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            },
                            None => match beneath::open_beneath(root_fd, Path::new(".")) {
                                Ok(fd) => fd,
                                Err(err) => {
                                    failures.push((
                                        cur_rel.clone(),
                                        err.to_string(),
                                        describe_residue(root_fd, &cur_rel),
                                    ));
                                    continue;
                                }
                            },
                        };
                        if let Ok(stat) = beneath::lstat_beneath(&parent_fd, Path::new(&leaf))
                            && stat.is_dir
                            && !stat.is_symlink
                            && let Err(err) = remove_dir_tree_in_dir(&parent_fd, &leaf)
                        {
                            failures.push((
                                cur_rel.clone(),
                                err.to_string(),
                                describe_residue(root_fd, &cur_rel),
                            ));
                            continue;
                        }
                        if let Err(err) =
                            beneath::create_symlink_beneath(&parent_fd, Path::new(&leaf), target)
                        {
                            failures.push((
                                cur_rel.clone(),
                                err.to_string(),
                                describe_residue(root_fd, &cur_rel),
                            ));
                        }
                    }
                    FsNodeSnapshot::Directory {
                        #[cfg(unix)]
                        mode,
                        children,
                    } => {
                        if let Err(err) = ensure_dir_chain_beneath(root_fd, &cur_rel) {
                            failures.push((
                                cur_rel.clone(),
                                err.to_string(),
                                describe_residue(root_fd, &cur_rel),
                            ));
                            continue;
                        }
                        // Schedule post-order chmod after children finish restoring.
                        #[cfg(unix)]
                        stack.push(RestoreTask::ChmodDir(cur_rel.clone(), *mode));
                        // Push children in reverse order so popping visits them ascending.
                        for (name, child_snap) in children.iter().rev() {
                            stack.push(RestoreTask::Visit(cur_rel.join(name), child_snap));
                        }
                    }
                }
            }
        }
    }
}

fn describe_residue(root_fd: &fs::File, rel: &Path) -> String {
    match beneath::lstat_beneath(root_fd, rel) {
        Ok(stat) if stat.is_symlink => format!("symlink remains at '{}'", rel.display()),
        Ok(stat) if stat.is_dir => format!("directory remains at '{}'", rel.display()),
        Ok(stat) => format!(
            "modified regular file ({} bytes) remains at '{}'",
            stat.len,
            rel.display()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            format!("path '{}' is missing on disk", rel.display())
        }
        Err(err) => format!("uninspectable residue at '{}': {err}", rel.display()),
    }
}

fn rollback_worktree(
    root_fd: &fs::File,
    state: &WorktreeRollbackState,
) -> Vec<(PathBuf, String, String)> {
    let mut failures = Vec::new();

    // 1. Remove paths that were Missing before Phase C (deepest first).
    let mut missing_paths: Vec<&PathBuf> = state
        .nodes
        .iter()
        .filter_map(|(path, snap)| matches!(snap, FsNodeSnapshot::Missing).then_some(path))
        .collect();
    missing_paths.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });
    for rel in missing_paths {
        restore_fs_node_beneath(root_fd, rel, &FsNodeSnapshot::Missing, &mut failures);
    }

    // 2. Prune newly created ancestor directories (deepest first) so replaced
    //    file/symlink ancestors can be cleanly restored.
    let mut created_dirs: Vec<&PathBuf> = state.created_dirs.iter().collect();
    created_dirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });
    for dir_rel in created_dirs {
        let _ = beneath::remove_empty_dir_beneath(root_fd, dir_rel);
    }

    // 3. Recreate pre-existing parent directories (shallowest first) that may
    //    have been pruned during deletion.
    let mut preserved: Vec<(&PathBuf, u32)> = state
        .preserved_dirs
        .iter()
        .map(|(path, mode)| (path, *mode))
        .collect();
    preserved.sort_by(|a, b| {
        a.0.components()
            .count()
            .cmp(&b.0.components().count())
            .then_with(|| a.0.cmp(b.0))
    });
    for (dir_rel, _mode) in &preserved {
        if let Err(err) = ensure_dir_chain_beneath(root_fd, dir_rel) {
            failures.push((
                (*dir_rel).clone(),
                err.to_string(),
                describe_residue(root_fd, dir_rel),
            ));
        }
    }

    // 4. Restore every pre-existing snapshotted node (shallowest first so
    //    ancestor file/symlink/directory restoration happens cleanly).
    let mut existing_nodes: Vec<(&PathBuf, &FsNodeSnapshot)> = state
        .nodes
        .iter()
        .filter(|(_, snap)| !matches!(snap, FsNodeSnapshot::Missing))
        .collect();
    existing_nodes.sort_by(|a, b| {
        a.0.components()
            .count()
            .cmp(&b.0.components().count())
            .then_with(|| a.0.cmp(b.0))
    });
    for (rel, snap) in existing_nodes {
        restore_fs_node_beneath(root_fd, rel, snap, &mut failures);
    }

    // 5. Re-apply preserved parent directory permissions via pinned fds after
    //    children are restored.
    #[cfg(unix)]
    {
        for (dir_rel, mode) in preserved.iter().rev() {
            if let Ok(stat) = beneath::lstat_beneath(root_fd, dir_rel)
                && stat.is_dir
                && !stat.is_symlink
            {
                let _ = fchmod_dir_beneath(root_fd, dir_rel, *mode);
            }
        }
    }

    failures
}

fn format_rollback_error(
    primary_message: String,
    worktree_failures: &[(PathBuf, String, String)],
    index_restore_err: Option<&io::Error>,
) -> CliError {
    if worktree_failures.is_empty() && index_restore_err.is_none() {
        return CliError::fatal(primary_message)
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128);
    }

    let mut details = vec![primary_message];
    details.push("working-tree/index rollback was incomplete:".to_string());
    for (path, err, residue) in worktree_failures {
        details.push(format!(
            "unrestored path '{}': {err} (residue: {residue})",
            path.display()
        ));
    }
    if let Some(err) = index_restore_err {
        details.push(format!(
            "unrestored index file: {err} (residue: target index may contain partial state)"
        ));
    }
    CliError::fatal(details.join("; "))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
        .with_hint(
            "inspect the repository with 'libra status', resolve the filesystem/permission issue, and recover with 'libra read-tree --reset -u HEAD' or 'libra restore --worktree .'",
        )
}

/// Build an [`IndexEntry`] stat cache directly from descriptor-pinned no-follow
/// `lstat_beneath` (and Unix `fstatat`) without resolving worktree pathnames.
fn index_entry_from_beneath(
    root_fd: &fs::File,
    name: &str,
    hash: ObjectHash,
    mode: u32,
    skip_worktree: bool,
) -> io::Result<IndexEntry> {
    let rel = Path::new(name);
    let stat = beneath::lstat_beneath(root_fd, rel)?;
    let size = u32::try_from(stat.len).unwrap_or(0);
    let mut entry = IndexEntry::new_from_blob(name.to_string(), hash, size);
    entry.ctime = Time::from_system_time(raw_lstat_system_time(stat.ctime_sec, stat.ctime_nsec));
    entry.mtime = Time::from_system_time(raw_lstat_system_time(stat.mtime_sec, stat.mtime_nsec));
    entry.mode = mode;
    entry.flags.skip_worktree = skip_worktree;
    entry.flags.intent_to_add = false;
    entry.flags.extended = entry.flags.extended_word().is_some();

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if let Ok((parent, leaf)) = split_rel_parent_leaf(rel)
            && let Ok(parent_fd) = match parent {
                Some(p) => beneath::open_beneath(root_fd, &p),
                None => beneath::open_beneath(root_fd, Path::new(".")),
            }
            && let Ok(c_leaf) = component_cstring(&leaf)
        {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: `parent_fd` is a verified pinned directory descriptor and
            // `c_leaf` is a single-component NUL-terminated CString.
            let rc = unsafe {
                libc::fstatat(
                    parent_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if rc == 0 {
                entry.dev = st.st_dev as u32;
                entry.ino = st.st_ino as u32;
                entry.uid = st.st_uid;
                entry.gid = st.st_gid;
            }
        }
    }

    Ok(entry)
}

fn refresh_index_stat_cache(
    target_index: &mut Index,
    old_index: &Index,
    plan: &WorktreeUpdatePlan,
    root_fd: &fs::File,
) {
    let written: HashSet<&str> = plan.to_write.iter().map(|op| op.path.as_str()).collect();
    let entries_snapshot: Vec<(String, ObjectHash, u32, bool)> = target_index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| {
            (
                entry.name.clone(),
                entry.hash,
                entry.mode,
                entry.flags.skip_worktree,
            )
        })
        .collect();

    for (name, hash, mode, skip_worktree) in entries_snapshot {
        if written.contains(name.as_str()) {
            if let Ok(refreshed) =
                index_entry_from_beneath(root_fd, &name, hash, mode, skip_worktree)
            {
                target_index.update(refreshed);
            }
        } else if let Some(prev) = old_index.get(&name, 0)
            && prev.hash == hash
            && prev.mode == mode
        {
            let mut preserved = IndexEntry {
                ctime: prev.ctime.clone(),
                mtime: prev.mtime.clone(),
                dev: prev.dev,
                ino: prev.ino,
                mode,
                uid: prev.uid,
                gid: prev.gid,
                size: prev.size,
                hash,
                flags: git_internal::internal::index::Flags {
                    assume_valid: prev.flags.assume_valid,
                    extended: false,
                    stage: 0,
                    name_length: prev.flags.name_length,
                    skip_worktree,
                    intent_to_add: false,
                },
                name,
            };
            preserved.flags.extended = preserved.flags.extended_word().is_some();
            target_index.update(preserved);
        }
    }
}

fn verify_index_path_writable_readonly(index_path: &Path) -> CliResult<()> {
    let parent = index_path.parent().ok_or_else(|| {
        CliError::fatal(format!(
            "invalid --index-file '{}': missing parent directory",
            index_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    let parent_meta = fs::metadata(parent).map_err(|err| {
        CliError::fatal(format!(
            "invalid --index-file '{}': parent directory is unavailable: {err}",
            index_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    if !parent_meta.is_dir() {
        return Err(CliError::fatal(format!(
            "invalid --index-file '{}': parent path is not a directory",
            index_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (parent_meta.permissions().mode() & 0o222) == 0 {
            return Err(CliError::fatal(format!(
                "invalid --index-file '{}': parent directory is not writable",
                index_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128));
        }
        if let Ok(meta) = fs::metadata(index_path)
            && (meta.permissions().mode() & 0o222) == 0
        {
            return Err(CliError::fatal(format!(
                "invalid --index-file '{}': target index file is read-only",
                index_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128));
        }
    }
    Ok(())
}

fn preflight_and_snapshot_index(resolved_path: &Path) -> CliResult<IndexFileSnapshot> {
    verify_index_path_writable_readonly(resolved_path)?;
    let parent = resolved_path.parent().ok_or_else(|| {
        CliError::fatal(format!(
            "invalid --index-file '{}': missing parent directory",
            resolved_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;

    // Verify real directory writability with a same-directory temp probe
    // before mutating the working tree.
    let probe = tempfile::NamedTempFile::new_in(parent).map_err(|err| {
        CliError::fatal(format!(
            "invalid --index-file '{}': parent directory is not writable: {err}",
            resolved_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    drop(probe);

    if resolved_path.exists() {
        let meta = fs::metadata(resolved_path).map_err(|err| {
            CliError::fatal(format!(
                "failed to stat index '{}': {err}",
                resolved_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
        })?;
        if meta.is_dir() {
            return Err(CliError::fatal(format!(
                "invalid --index-file '{}': path is a directory",
                resolved_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128));
        }
        let bytes = fs::read(resolved_path).map_err(|err| {
            CliError::fatal(format!(
                "failed to snapshot index '{}': {err}",
                resolved_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
        })?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(meta.permissions().mode() & 0o7777)
        };
        Ok(IndexFileSnapshot {
            resolved_path: resolved_path.to_path_buf(),
            existed: true,
            bytes,
            #[cfg(unix)]
            mode,
        })
    } else {
        Ok(IndexFileSnapshot {
            resolved_path: resolved_path.to_path_buf(),
            existed: false,
            bytes: Vec::new(),
            #[cfg(unix)]
            mode: None,
        })
    }
}

fn save_target_index(
    index: &Index,
    snapshot: &IndexFileSnapshot,
    is_repo_index: bool,
) -> io::Result<()> {
    check_debug_index_save_failpoint()?;

    if is_repo_index {
        crate::utils::index_tx::publish(index, &snapshot.resolved_path)
            .map(|_| ())
            .map_err(|err| io::Error::other(err.to_string()))
    } else {
        #[cfg(unix)]
        let mode = Some(snapshot.mode.unwrap_or_else(default_umask_file_mode));
        crate::utils::index_tx::write_external_index(
            index,
            &snapshot.resolved_path,
            #[cfg(unix)]
            mode,
        )
    }
}

fn restore_index_snapshot(snapshot: &IndexFileSnapshot) -> io::Result<()> {
    if !snapshot.existed {
        match fs::remove_file(&snapshot.resolved_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    let parent = snapshot
        .resolved_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&snapshot.bytes)?;
    temp.flush()?;
    #[cfg(unix)]
    if let Some(mode) = snapshot.mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(mode))?;
    }
    temp.persist(&snapshot.resolved_path)
        .map(|_| ())
        .map_err(|err| err.error)
}

#[cfg(unix)]
fn default_umask_file_mode() -> u32 {
    // Query process umask safely without permanently changing it; fallback to 0o644.
    // SAFETY: `umask` is a POSIX syscall with no pointer arguments.
    let current_umask = unsafe {
        let old = libc::umask(0o022);
        libc::umask(old);
        old
    };
    0o666 & !(current_umask as u32 & 0o777)
}

#[cfg(debug_assertions)]
fn debug_test_hooks_enabled() -> bool {
    std::env::var("LIBRA_TEST").as_deref() == Ok("1")
}

#[cfg(debug_assertions)]
fn check_debug_write_failpoint(rel_path: &str, applied_count: usize) -> io::Result<()> {
    if !debug_test_hooks_enabled() {
        return Ok(());
    }
    if let Ok(target) = std::env::var("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH")
        && target == rel_path
    {
        return Err(io::Error::other(format!(
            "injected read-tree worktree write failure at '{rel_path}'"
        )));
    }
    if let Ok(raw) = std::env::var("LIBRA_TEST_READ_TREE_FAIL_WRITE_AFTER")
        && let Ok(limit) = raw.parse::<usize>()
        && applied_count >= limit
    {
        return Err(io::Error::other(format!(
            "injected read-tree worktree write failure after {applied_count} writes at '{rel_path}'"
        )));
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
fn check_debug_write_failpoint(_rel_path: &str, _applied_count: usize) -> io::Result<()> {
    Ok(())
}

#[cfg(debug_assertions)]
fn check_debug_restore_failpoint(rel_path: &Path) -> io::Result<()> {
    if !debug_test_hooks_enabled() {
        return Ok(());
    }
    let rel_str = rel_path.to_string_lossy().replace('\\', "/");
    if let Ok(target) = std::env::var("LIBRA_TEST_READ_TREE_FAIL_RESTORE_PATH")
        && target == rel_str
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("injected read-tree rollback restore failure at '{rel_str}'"),
        ));
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
fn check_debug_restore_failpoint(_rel_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(debug_assertions)]
fn check_debug_index_save_failpoint() -> io::Result<()> {
    if debug_test_hooks_enabled()
        && std::env::var("LIBRA_TEST_READ_TREE_FAIL_INDEX_SAVE").as_deref() == Ok("1")
    {
        return Err(io::Error::other("injected read-tree index save failure"));
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
fn check_debug_index_save_failpoint() -> io::Result<()> {
    Ok(())
}

#[cfg(debug_assertions)]
fn record_debug_applied_path(rel_path: &str) {
    if !debug_test_hooks_enabled() {
        return;
    }
    if let Ok(trace_path) = std::env::var("LIBRA_TEST_READ_TREE_TRACE_PATH")
        && let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(trace_path)
    {
        let _ = writeln!(file, "{rel_path}");
    }
}

#[cfg(not(debug_assertions))]
fn record_debug_applied_path(_rel_path: &str) {}

/// Resolve `--index-file` relative to `cwd` and fail closed on invalid,
/// missing-parent, directory, or dangling-symlink targets before touching any
/// repository index (RT-01 / RT-02 security contract).
fn resolve_and_validate_index_file(raw: &str, cwd: &Path) -> CliResult<PathBuf> {
    if raw.is_empty() {
        return Err(CliError::fatal("index file path cannot be empty")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }
    let candidate = {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
    };

    if let Ok(sym_meta) = fs::symlink_metadata(&candidate) {
        if sym_meta.file_type().is_symlink() {
            let target_meta = fs::metadata(&candidate).map_err(|err| {
                CliError::fatal(format!(
                    "invalid --index-file symlink '{}': {err}",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
            })?;
            if target_meta.is_dir() {
                return Err(CliError::fatal(format!(
                    "invalid --index-file '{}': symlink target is a directory",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128));
            }
            return fs::canonicalize(&candidate).map_err(|err| {
                CliError::fatal(format!(
                    "failed to resolve --index-file symlink '{}': {err}",
                    candidate.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
            });
        }
        if sym_meta.is_dir() {
            return Err(CliError::fatal(format!(
                "invalid --index-file '{}': path is a directory",
                candidate.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128));
        }
    }

    let parent = candidate.parent().ok_or_else(|| {
        CliError::fatal(format!(
            "invalid --index-file '{}': missing parent directory",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    let parent_meta = fs::metadata(parent).map_err(|err| {
        CliError::fatal(format!(
            "invalid --index-file '{}': parent directory is unavailable: {err}",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128)
    })?;
    if !parent_meta.is_dir() {
        return Err(CliError::fatal(format!(
            "invalid --index-file '{}': parent path is not a directory",
            candidate.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
        .with_exit_code(128));
    }
    Ok(candidate)
}

/// Object-storage facade used by `read-tree`.
///
/// Non-dry-run uses the repository's configured [`ClientStorage`].
/// Dry-run (`-n`/`--dry-run`) uses either local no-create storage or
/// [`ReadOnlyRemoteObjectStore`], which reads existing local objects without
/// creating directories and caches any remote fetches strictly in a private
/// ephemeral `TempDir` outside `.libra/` that is dropped when the command ends.
pub(crate) enum ReadTreeObjectStore {
    Client(ClientStorage),
    ReadOnlyRemote(ReadOnlyRemoteObjectStore),
}

fn canonicalize_existing_or_ancestor(path: &Path) -> io::Result<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Ok(canon);
    }
    let mut suffix: Vec<OsString> = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canon.push(part);
            }
            return Ok(canon);
        }
        cursor = parent;
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("unable to canonicalize path '{}'", path.display()),
    ))
}

/// Returns `true` when `candidate`'s canonical path (following symlinks) is equal
/// to or inside `storage`'s canonical path. Fails closed if either path cannot
/// be canonicalized.
fn is_path_inside_storage(candidate: &Path, storage: &Path) -> io::Result<bool> {
    let canonical_storage = canonicalize_existing_or_ancestor(storage)?;
    let canonical_candidate = fs::canonicalize(candidate)?;
    Ok(canonical_candidate == canonical_storage
        || canonical_candidate.starts_with(&canonical_storage))
}

fn create_ephemeral_cache_outside_storage_from_candidates(
    storage: &Path,
    candidates: &[PathBuf],
) -> io::Result<tempfile::TempDir> {
    let canonical_storage = canonicalize_existing_or_ancestor(storage)?;
    let mut seen = HashSet::new();

    for candidate in candidates {
        let Ok(canonical_candidate) = fs::canonicalize(candidate) else {
            continue;
        };
        if !seen.insert(canonical_candidate.clone()) {
            continue;
        }
        match is_path_inside_storage(&canonical_candidate, &canonical_storage) {
            Ok(false) => {}
            Ok(true) | Err(_) => continue,
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("libra-read-tree-ro-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let Ok(temp_dir) = builder.tempdir_in(&canonical_candidate) else {
            continue;
        };
        if !matches!(
            is_path_inside_storage(temp_dir.path(), &canonical_storage),
            Ok(false)
        ) {
            drop(temp_dir);
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(temp_dir.path(), fs::Permissions::from_mode(0o700))?;
        }
        return Ok(temp_dir);
    }

    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "refusing to place read-only dry-run cache inside repository storage directory",
    ))
}

fn create_ephemeral_cache_outside_storage(storage: &Path) -> io::Result<tempfile::TempDir> {
    let candidates = vec![std::env::temp_dir()];
    #[cfg(unix)]
    let mut candidates = candidates;
    #[cfg(unix)]
    {
        candidates.push(PathBuf::from("/tmp"));
        candidates.push(PathBuf::from("/var/tmp"));
    }
    create_ephemeral_cache_outside_storage_from_candidates(storage, &candidates)
}

/// Strictly read-only tiered storage adapter for `read-tree -n` under remote
/// (`s3`/`r2`) configuration.
///
/// Reads `.libra/objects` (and alternates) via `LocalStorage::open_no_create_with_alternates`
/// without creating directories or caching into `.libra/objects/`. Any object
/// fetched from the remote durable tier is verified and cached exclusively in
/// `_ephemeral_cache_dir`, which is guaranteed to live outside `.libra/` and is
/// deleted on drop.
pub(crate) struct ReadOnlyRemoteObjectStore {
    // Field drop order matters: drop `tiered_ephemeral` and `local_readonly`,
    // shut down `runtime` without blocking (safe inside async `execute_safe`),
    // and let `_ephemeral_cache_dir` remove its temp dir last.
    tiered_ephemeral: Option<Arc<TieredStorage>>,
    local_readonly: Option<Arc<LocalStorage>>,
    local_objects_dir: PathBuf,
    runtime: Option<tokio::runtime::Runtime>,
    _ephemeral_cache_dir: tempfile::TempDir,
}

impl Drop for ReadOnlyRemoteObjectStore {
    fn drop(&mut self) {
        let _ = self.tiered_ephemeral.take();
        let _ = self.local_readonly.take();
        if let Some(runtime) = self.runtime.take() {
            // `execute_safe` runs inside an async Tokio runtime; shutting down
            // in the background avoids Tokio's blocking-drop panic.
            runtime.shutdown_background();
        }
    }
}

impl ReadOnlyRemoteObjectStore {
    fn new(
        storage_dir: &Path,
        local_objects_dir: PathBuf,
        remote: RemoteStorage,
        threshold: usize,
        cache_size: usize,
    ) -> io::Result<Self> {
        let ephemeral_cache_dir = create_ephemeral_cache_outside_storage(storage_dir)?;
        let ephemeral_local = LocalStorage::try_new(ephemeral_cache_dir.path().to_path_buf())?;
        let tiered_ephemeral = Arc::new(TieredStorage::new(
            ephemeral_local,
            remote,
            threshold,
            cache_size,
        ));
        let local_readonly = Arc::new(LocalStorage::open_no_create_with_alternates(
            local_objects_dir.clone(),
        ));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        Ok(Self {
            tiered_ephemeral: Some(tiered_ephemeral),
            local_readonly: Some(local_readonly),
            local_objects_dir,
            runtime: Some(runtime),
            _ephemeral_cache_dir: ephemeral_cache_dir,
        })
    }

    #[cfg(test)]
    fn ephemeral_cache_path(&self) -> &Path {
        self._ephemeral_cache_dir.path()
    }

    fn local(&self) -> Result<Arc<LocalStorage>, GitError> {
        self.local_readonly.as_ref().map(Arc::clone).ok_or_else(|| {
            GitError::IOError(io::Error::other(
                "read-only local storage backend is unavailable",
            ))
        })
    }

    fn tiered(&self) -> Result<Arc<TieredStorage>, GitError> {
        self.tiered_ephemeral
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| {
                GitError::IOError(io::Error::other(
                    "read-only remote storage backend is unavailable",
                ))
            })
    }

    fn run_blocking<F, T>(&self, future: F) -> Result<T, GitError>
    where
        F: std::future::Future<Output = Result<T, GitError>> + Send + 'static,
        T: Send + 'static,
    {
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            GitError::IOError(io::Error::other(
                "read-only remote storage runtime is unavailable",
            ))
        })?;
        let hash_kind = get_hash_kind();
        let (tx, rx) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            git_internal::hash::set_hash_kind(hash_kind);
            let res = future.await;
            let _ = tx.send(res);
        });
        rx.recv().map_err(|_| {
            GitError::IOError(io::Error::other(
                "read-only remote storage worker exited before returning a result",
            ))
        })?
    }

    fn get_typed(&self, oid: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let hash = *oid;
        let policy = read_policy();
        self.run_blocking(async move {
            if policy == ReadPolicy::Remote {
                match tiered.get(&hash).await {
                    Ok(hit) => return Ok(hit),
                    Err(GitError::ObjectNotFound(_)) => return local.get(&hash).await,
                    Err(err) => return Err(err),
                }
            }
            match local.get(&hash).await {
                Ok(hit) => Ok(hit),
                Err(GitError::ObjectNotFound(_)) if policy == ReadPolicy::LocalOnly => {
                    Err(GitError::ObjectNotFound(format!(
                        "object {hash} is not in the local store; the offline/local read policy forbids fetching it from the durable tier"
                    )))
                }
                Err(GitError::ObjectNotFound(_)) => tiered.get(&hash).await,
                Err(err) => Err(err),
            }
        })
    }

    fn get_typed_bounded(
        &self,
        oid: &ObjectHash,
        limit: u64,
    ) -> Result<(Vec<u8>, ObjectType), GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let hash = *oid;
        let policy = read_policy();
        self.run_blocking(async move {
            if policy == ReadPolicy::Remote {
                match tiered.get_typed_bounded(&hash, limit).await {
                    Ok(hit) => return Ok(hit),
                    Err(GitError::ObjectNotFound(_)) => {
                        return local.get_typed_bounded(&hash, limit).await;
                    }
                    Err(err) => return Err(err),
                }
            }
            match local.get_typed_bounded(&hash, limit).await {
                Ok(hit) => Ok(hit),
                Err(GitError::ObjectNotFound(_)) if policy == ReadPolicy::LocalOnly => {
                    Err(GitError::ObjectNotFound(format!(
                        "object {hash} is not in the local store; the offline/local read policy forbids fetching it from the durable tier"
                    )))
                }
                Err(GitError::ObjectNotFound(_)) => tiered.get_typed_bounded(&hash, limit).await,
                Err(err) => Err(err),
            }
        })
    }

    fn get_object_type_bounded(&self, oid: &ObjectHash) -> Result<ObjectType, GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let hash = *oid;
        let policy = read_policy();
        self.run_blocking(async move {
            if policy == ReadPolicy::Remote {
                match tiered.object_type_bounded_probe(&hash).await {
                    Ok(obj_type) => return Ok(obj_type),
                    Err(GitError::ObjectNotFound(_)) => {
                        return local.object_type_bounded_probe(&hash).await;
                    }
                    Err(err) => return Err(err),
                }
            }
            match local.object_type_bounded_probe(&hash).await {
                Ok(obj_type) => Ok(obj_type),
                Err(GitError::ObjectNotFound(_)) if policy == ReadPolicy::LocalOnly => {
                    Err(GitError::ObjectNotFound(format!(
                        "object {hash} is not in the local store; the offline/local read policy forbids fetching it from the durable tier"
                    )))
                }
                Err(GitError::ObjectNotFound(_)) => tiered.object_type_bounded_probe(&hash).await,
                Err(err) => Err(err),
            }
        })
    }

    fn get_object_types_bounded_many(
        &self,
        oids: &[ObjectHash],
    ) -> Result<HashMap<ObjectHash, ObjectType>, GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let hashes = oids.to_vec();
        let policy = read_policy();
        self.run_blocking(async move {
            let mut found = local.object_types_bounded_probe(&hashes).await?;
            if policy == ReadPolicy::LocalOnly {
                return Ok(found);
            }
            let missing: Vec<ObjectHash> = hashes
                .into_iter()
                .filter(|h| !found.contains_key(h))
                .collect();
            if !missing.is_empty() {
                let remote_found = tiered.object_types_bounded_probe(&missing).await?;
                found.extend(remote_found);
            }
            Ok(found)
        })
    }

    fn object_size(&self, oid: &ObjectHash) -> Result<Option<u64>, GitError> {
        if read_policy() == ReadPolicy::Remote {
            return Ok(None);
        }
        let local = self.local()?;
        let hash = *oid;
        self.run_blocking(async move { local.object_size(&hash).await })
    }

    fn exist_checked(&self, oid: &ObjectHash) -> Result<bool, GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let hash = *oid;
        let policy = read_policy();
        self.run_blocking(async move {
            if local.exist_checked(&hash).await? {
                return Ok(true);
            }
            if policy == ReadPolicy::LocalOnly {
                return Ok(false);
            }
            tiered.exist_checked(&hash).await
        })
    }

    async fn search_checked(&self, prefix: &str) -> Result<Vec<ObjectHash>, GitError> {
        let local = self.local()?;
        let tiered = self.tiered()?;
        let policy = read_policy();
        let mut results = local.search_checked(prefix).await?;
        if policy != ReadPolicy::LocalOnly {
            let remote = tiered.search_checked(prefix).await?;
            results.extend(remote);
            results.sort_by_key(ToString::to_string);
            results.dedup();
        }
        Ok(results)
    }
}

impl TreeObjectReader for ReadTreeObjectStore {
    fn get_tree_object(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        self.get_typed(object_id)
    }
}

impl crate::command::maintenance::ReachabilityObjectReader for ReadTreeObjectStore {
    fn get(&self, object_id: &ObjectHash) -> Result<Vec<u8>, GitError> {
        ReadTreeObjectStore::get_typed(self, object_id).map(|(data, _)| data)
    }

    fn get_typed(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        ReadTreeObjectStore::get_typed(self, object_id)
    }

    fn get_object_type(&self, object_id: &ObjectHash) -> Result<ObjectType, GitError> {
        ReadTreeObjectStore::get_object_type(self, object_id)
    }

    fn exist_checked(&self, object_id: &ObjectHash) -> Result<bool, GitError> {
        ReadTreeObjectStore::exist_checked(self, object_id)
    }
}

impl ReadTreeObjectStore {
    fn get_typed(&self, oid: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        match self {
            Self::Client(storage) => storage.get_typed(oid),
            Self::ReadOnlyRemote(remote) => remote.get_typed(oid),
        }
    }

    fn get_typed_bounded(
        &self,
        oid: &ObjectHash,
        limit: u64,
    ) -> Result<(Vec<u8>, ObjectType), GitError> {
        match self {
            Self::Client(storage) => storage.get_typed_with_limit(oid, limit),
            Self::ReadOnlyRemote(remote) => remote.get_typed_bounded(oid, limit),
        }
    }

    fn get_object_type(&self, oid: &ObjectHash) -> Result<ObjectType, GitError> {
        match self {
            Self::Client(storage) => storage.get_object_type(oid),
            Self::ReadOnlyRemote(remote) => remote.get_object_type_bounded(oid),
        }
    }

    fn get_object_type_bounded(&self, oid: &ObjectHash) -> Result<ObjectType, GitError> {
        match self {
            Self::Client(storage) => storage.get_object_type_bounded(oid),
            Self::ReadOnlyRemote(remote) => remote.get_object_type_bounded(oid),
        }
    }

    fn get_object_types_bounded_many(
        &self,
        oids: &[ObjectHash],
    ) -> Result<HashMap<ObjectHash, ObjectType>, GitError> {
        match self {
            Self::Client(storage) => storage.get_object_types_bounded_many(oids),
            Self::ReadOnlyRemote(remote) => remote.get_object_types_bounded_many(oids),
        }
    }

    fn object_size(&self, oid: &ObjectHash) -> Result<Option<u64>, GitError> {
        match self {
            Self::Client(storage) => storage.object_size(oid),
            Self::ReadOnlyRemote(remote) => remote.object_size(oid),
        }
    }

    fn exist_checked(&self, oid: &ObjectHash) -> Result<bool, GitError> {
        match self {
            Self::Client(storage) => storage.exist_checked(oid),
            Self::ReadOnlyRemote(remote) => remote.exist_checked(oid),
        }
    }

    async fn search_checked(&self, prefix: &str) -> Result<Vec<ObjectHash>, GitError> {
        match self {
            Self::Client(storage) => storage.search_checked(prefix).await,
            Self::ReadOnlyRemote(remote) => remote.search_checked(prefix).await,
        }
    }

    /// Preflight one target blob's existence and type without buffering an
    /// unbounded body. Returns `Ok(true)` if the object's size was also already
    /// bounded and verified against `size_limit`, or `Ok(false)` if only the
    /// header/4 MiB type probe ran.
    fn preflight_blob_header(
        &self,
        oid: &ObjectHash,
        path: &str,
        size_limit: u64,
    ) -> CliResult<bool> {
        match self.get_object_type_bounded(oid) {
            Ok(ObjectType::Blob) => Ok(false),
            Ok(actual) => Err(CliError::fatal(format!(
                "failed to load blob {oid} for '{path}': expected blob object, found {actual}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)),
            Err(GitError::InvalidObjectInfo(detail))
                if detail.contains("exceeds") || detail.contains("budget") =>
            {
                // Remote object above the 4 MiB header-probe cap: check strictly
                // against `size_limit` before touching the worktree (remote S3
                // rejects oversized payloads at `meta.size` header check before
                // downloading the body).
                match self.get_typed_bounded(oid, size_limit) {
                    Ok((_, ObjectType::Blob)) => Ok(true),
                    Ok((_, actual)) => Err(CliError::fatal(format!(
                        "failed to load blob {oid} for '{path}': expected blob object, found {actual}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)),
                    Err(err) => Err(CliError::fatal(format!(
                        "failed to load blob {oid} for '{path}': {err}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)),
                }
            }
            Err(err) => Err(CliError::fatal(format!(
                "failed to load blob {oid} for '{path}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)),
        }
    }

    /// Enforce `size_limit` during pre-first-write preflight for any blob that
    /// cannot stream directly from a local loose object (packed objects, delta
    /// chains, alternates, and remote-only blobs).
    fn preflight_non_loose_blob_size(
        &self,
        oid: &ObjectHash,
        path: &str,
        size_limit: u64,
    ) -> CliResult<()> {
        match self.object_size(oid) {
            Ok(Some(cost)) if cost > size_limit => Err(CliError::fatal(format!(
                "blob {oid} for '{path}' requires {cost} bytes from non-loose storage, exceeding read-tree limit ({size_limit} bytes)"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)),
            Ok(Some(_)) => Ok(()),
            Ok(None) => {
                // Remote-only object: `object_type_bounded_probe` already
                // verified the object fits within `REMOTE_TYPE_PROBE_MAX_BYTES`.
                // When `size_limit` is stricter than that ceiling, enforce it
                // explicitly before touching the worktree.
                if REMOTE_TYPE_PROBE_MAX_BYTES <= size_limit {
                    return Ok(());
                }
                match self.get_typed_bounded(oid, size_limit) {
                    Ok((_, ObjectType::Blob)) => Ok(()),
                    Ok((_, actual)) => Err(CliError::fatal(format!(
                        "failed to load blob {oid} for '{path}': expected blob object, found {actual}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)),
                    Err(err) => Err(CliError::fatal(format!(
                        "blob {oid} for '{path}' exceeds read-tree non-loose limit ({size_limit} bytes): {err}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128)),
                }
            }
            Err(err) => Err(CliError::fatal(format!(
                "failed to inspect size of blob {oid} for '{path}': {err}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)),
        }
    }

    fn local_objects_base_path(&self) -> &Path {
        match self {
            Self::Client(storage) => storage.base_path(),
            Self::ReadOnlyRemote(remote) => &remote.local_objects_dir,
        }
    }

    /// Returns `Ok(true)` if `oid` is available as a valid local loose blob
    /// that can be streamed in O(1) RAM via [`LooseBlobVerifyingReader`].
    fn can_stream_loose_blob(&self, oid: &ObjectHash) -> io::Result<bool> {
        Ok(self.open_loose_blob_stream(oid)?.is_some())
    }

    /// Open a streaming verifying reader directly over a local loose blob file
    /// when available, avoiding full-blob memory buffering during `read-tree -u`.
    fn open_loose_blob_stream(
        &self,
        oid: &ObjectHash,
    ) -> io::Result<Option<LooseBlobVerifyingReader>> {
        if read_policy() == ReadPolicy::Remote {
            return Ok(None);
        }
        let hex = oid.to_string();
        if hex.len() < 4 {
            return Ok(None);
        }
        let loose_path = self
            .local_objects_base_path()
            .join(&hex[..2])
            .join(&hex[2..]);
        LooseBlobVerifyingReader::open(&loose_path, *oid)
    }
}

/// Strictly read-only resolver for `LIBRA_STORAGE_*` and `libra.repoid` used by
/// `read-tree -n`. Never opens a read-write DB connection, never triggers SQLite
/// schema migration, never creates WAL/lock files, and never writes `libra.repoid`.
struct ReadOnlyStorageConfigResolver {
    repo_store: Option<Arc<dyn ConfigStore>>,
}

impl ReadOnlyStorageConfigResolver {
    async fn open(storage_dir: &Path) -> Self {
        let repo_store = crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
            .await
            .ok();
        Self { repo_store }
    }

    async fn read_repo_id(&self) -> Option<String> {
        let store = self.repo_store.as_ref()?;
        let entry = ConfigKv::get_with_store(store.as_ref(), "libra.repoid")
            .await
            .ok()??;
        let value = entry.value.trim().to_string();
        if value.is_empty() || value == "unknown-repo" {
            None
        } else {
            Some(value)
        }
    }

    async fn decrypt_repo_value(&self, hex_ciphertext: &str) -> Result<String, String> {
        let ciphertext = hex::decode(hex_ciphertext)
            .map_err(|err| format!("failed to decode encrypted config value: {err}"))?;
        // 1. Check `~/.libra/vault-keys/<repo-id>` read-only if `libra.repoid` exists.
        if let Some(repo_id) = self.read_repo_id().await
            && let Some(home) = crate::utils::util::home_dir()
        {
            let key_path = home.join(".libra").join("vault-keys").join(&repo_id);
            if let Ok(raw_hex) = tokio::fs::read_to_string(&key_path).await
                && let Ok(key) = hex::decode(raw_hex.trim())
            {
                return crate::internal::vault::decrypt_token(&key, &ciphertext)
                    .map_err(|err| format!("failed to decrypt local vault value: {err}"));
            }
        }
        // 2. Fall back to `vault.unsealkey` inside the already-open read-only repo config store.
        if let Some(store) = self.repo_store.as_ref()
            && let Ok(Some(entry)) =
                ConfigKv::get_with_store(store.as_ref(), "vault.unsealkey").await
            && let Ok(key) = hex::decode(entry.value.trim())
        {
            return crate::internal::vault::decrypt_token(&key, &ciphertext)
                .map_err(|err| format!("failed to decrypt local vault value: {err}"));
        }
        Err("vault not initialized for local scope — cannot decrypt value".to_string())
    }

    async fn decrypt_global_value(hex_ciphertext: &str) -> Result<String, String> {
        let ciphertext = hex::decode(hex_ciphertext)
            .map_err(|err| format!("failed to decode encrypted global config value: {err}"))?;
        for path in crate::internal::vault::global_unseal_key_candidates() {
            if let Ok(raw_hex) = tokio::fs::read_to_string(&path).await
                && let Ok(key) = hex::decode(raw_hex.trim())
            {
                return crate::internal::vault::decrypt_token(&key, &ciphertext)
                    .map_err(|err| format!("failed to decrypt global vault value: {err}"));
            }
        }
        Err("vault not initialized for global scope — cannot decrypt value".to_string())
    }

    async fn get_from_global_readonly(vault_key: &str) -> Result<Option<String>, String> {
        let Some(resolution) = crate::internal::config::global_config_resolution() else {
            return Ok(None);
        };
        let global_path = resolution.path;
        let parent = global_path.parent();
        let has_redb = parent.is_some_and(crate::storage::runtime::has_redb_storage_markers);
        if !global_path.exists() && !has_redb {
            return Ok(None);
        }

        let backend = if has_redb {
            StorageBackendKind::Redb
        } else {
            StorageBackendKind::Sqlite
        };
        let entry = match backend {
            StorageBackendKind::Redb => {
                let Some(parent_dir) = parent else {
                    return Ok(None);
                };
                let store = crate::storage::config_store::open_config_scope_for_read(
                    parent_dir,
                    DatabaseRole::GlobalConfig,
                    StorageBackendKind::Redb,
                )
                .await
                .map_err(|err| format!("failed to open global config read-only: {err}"))?;
                ConfigKv::get_with_store(store.as_ref(), vault_key)
                    .await
                    .map_err(|err| format!("failed to read global config: {err}"))?
            }
            StorageBackendKind::Sqlite => {
                let conn = schema::open_readonly_connection_for_role(
                    &global_path,
                    Duration::from_millis(200),
                    DatabaseRole::GlobalConfig,
                )
                .await
                .map_err(|err| format!("failed to open global config read-only: {err}"))?;
                match ConfigKv::get_with_conn(&conn, vault_key).await {
                    Ok(found) => found,
                    Err(err) if err.to_string().contains("no such table") => return Ok(None),
                    Err(err) => return Err(format!("failed to read global config: {err}")),
                }
            }
        };

        match entry {
            Some(entry) if entry.encrypted => {
                Self::decrypt_global_value(&entry.value).await.map(Some)
            }
            Some(entry) => Ok(Some(entry.value)),
            None => Ok(None),
        }
    }

    async fn resolve_setting(&self, name: &'static str) -> Result<Option<String>, &'static str> {
        if let Ok(value) = std::env::var(name) {
            return Ok(Some(value));
        }
        let vault_key = format!("vault.env.{name}");
        if let Some(store) = self.repo_store.as_ref() {
            match ConfigKv::get_with_store(store.as_ref(), &vault_key).await {
                Ok(Some(entry)) => {
                    if entry.encrypted {
                        let decrypted = self
                            .decrypt_repo_value(&entry.value)
                            .await
                            .map_err(|_| name)?;
                        return Ok(Some(decrypted));
                    }
                    return Ok(Some(entry.value));
                }
                Ok(None) => {}
                Err(_) => return Err(name),
            }
        }
        match Self::get_from_global_readonly(&vault_key).await {
            Ok(Some(value)) => Ok(Some(value)),
            Ok(None) => Ok(None),
            Err(msg) if msg.starts_with("failed to decrypt") => Err(name),
            Err(_) => Ok(None),
        }
    }
}

/// Open object storage for `read-tree -n` strictly read-only.
///
/// Never calls `util::try_objects_storage()`, never creates directories inside
/// `.libra/`, never opens a writable DB or triggers SQLite migrations, and when
/// remote (`s3`/`r2`) storage is configured, routes remote fetches through a
/// [`ReadOnlyRemoteObjectStore`] whose cache lives in an ephemeral `TempDir`
/// outside `.libra/`.
pub(crate) async fn open_readonly_object_storage(
    scope: &PinnedRequestScope,
) -> CliResult<ReadTreeObjectStore> {
    let config_err = |var: &'static str| {
        CliError::fatal(format!("failed to read storage configuration for {var}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    };

    let resolver = ReadOnlyStorageConfigResolver::open(&scope.storage).await;
    let storage_type = resolver
        .resolve_setting("LIBRA_STORAGE_TYPE")
        .await
        .map_err(config_err)?;

    let Some(storage_type) = storage_type else {
        return Ok(ReadTreeObjectStore::Client(
            ClientStorage::init_local_existing_with_alternates(scope.storage.join("objects")),
        ));
    };

    if storage_type == "local" {
        return Ok(ReadTreeObjectStore::Client(
            ClientStorage::init_local_existing_with_alternates(scope.storage.join("objects")),
        ));
    }

    if !matches!(storage_type.as_str(), "s3" | "r2") {
        return Err(config_err("LIBRA_STORAGE_TYPE"));
    }

    let bucket = match resolver
        .resolve_setting("LIBRA_STORAGE_BUCKET")
        .await
        .map_err(config_err)?
    {
        Some(bucket) if !bucket.is_empty() => bucket,
        Some(_) => return Err(config_err("LIBRA_STORAGE_BUCKET")),
        None => "libra".to_string(),
    };
    let endpoint = resolver
        .resolve_setting("LIBRA_STORAGE_ENDPOINT")
        .await
        .map_err(config_err)?;
    if let Some(ep) = endpoint.as_deref()
        && url::Url::parse(ep).is_err()
    {
        return Err(config_err("LIBRA_STORAGE_ENDPOINT"));
    }
    let region = resolver
        .resolve_setting("LIBRA_STORAGE_REGION")
        .await
        .map_err(config_err)?;
    let key = resolver
        .resolve_setting("LIBRA_STORAGE_ACCESS_KEY")
        .await
        .map_err(config_err)?;
    if key.as_deref().is_some_and(str::is_empty) {
        return Err(config_err("LIBRA_STORAGE_ACCESS_KEY"));
    }
    let secret = resolver
        .resolve_setting("LIBRA_STORAGE_SECRET_KEY")
        .await
        .map_err(config_err)?;
    if secret.as_deref().is_some_and(str::is_empty) {
        return Err(config_err("LIBRA_STORAGE_SECRET_KEY"));
    }
    let allow_http = resolver
        .resolve_setting("LIBRA_STORAGE_ALLOW_HTTP")
        .await
        .map_err(config_err)?;
    let threshold = match resolver
        .resolve_setting("LIBRA_STORAGE_THRESHOLD")
        .await
        .map_err(config_err)?
    {
        Some(raw) => raw.parse().unwrap_or(DEFAULT_STORAGE_THRESHOLD_BYTES),
        None => DEFAULT_STORAGE_THRESHOLD_BYTES,
    };
    let cache_size = match resolver
        .resolve_setting("LIBRA_STORAGE_CACHE_SIZE")
        .await
        .map_err(config_err)?
    {
        Some(raw) => raw.parse().unwrap_or(DEFAULT_CACHE_SIZE_BYTES),
        None => DEFAULT_CACHE_SIZE_BYTES,
    };

    let mut builder = object_store::aws::AmazonS3Builder::new().with_bucket_name(&bucket);
    builder = builder.with_retry(object_store::RetryConfig {
        backoff: object_store::BackoffConfig {
            init_backoff: Duration::from_millis(200),
            max_backoff: Duration::from_secs(10),
            base: 2.0,
        },
        max_retries: 5,
        retry_timeout: Duration::from_secs(60),
    });
    if let Some(endpoint) = endpoint {
        builder = builder.with_endpoint(endpoint);
    }
    if let Some(region) = region {
        builder = builder.with_region(region);
    }
    if let Some(key) = key {
        builder = builder.with_access_key_id(key);
    }
    if let Some(secret) = secret {
        builder = builder.with_secret_access_key(secret);
    }
    if allow_http.as_deref() == Some("true") {
        builder = builder.with_allow_http(true);
    }
    let object_store: Arc<dyn object_store::ObjectStore> = Arc::new(
        builder
            .build()
            .map_err(|_| config_err("LIBRA_STORAGE_TYPE"))?,
    );

    let remote = match resolver.read_repo_id().await {
        Some(repo_id) => RemoteStorage::new_with_prefix(object_store, repo_id),
        None => RemoteStorage::new(object_store),
    };
    let store = ReadOnlyRemoteObjectStore::new(
        &scope.storage,
        scope.storage.join("objects"),
        remote,
        threshold,
        cache_size,
    )
    .map_err(|err| {
        CliError::fatal(format!(
            "failed to initialize read-only remote dry-run storage: {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    Ok(ReadTreeObjectStore::ReadOnlyRemote(store))
}

fn first_rev_operator_readonly(spec: &str) -> Option<usize> {
    spec.bytes().position(|b| b == b'^' || b == b'~')
}

fn invalid_tree_ish_err(tree_ish: &str, detail: impl std::fmt::Display) -> CliError {
    CliError::fatal(format!("not a valid tree-ish '{tree_ish}': {detail}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn peel_object_readonly(
    storage: &ReadTreeObjectStore,
    start: ObjectHash,
    expected: Option<ObjectType>,
    display_name: &str,
) -> CliResult<ObjectHash> {
    let mut current = start;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current) {
            return Err(CliError::fatal(format!(
                "tree-ish '{display_name}' is corrupt: tag cycle detected"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        let (data, obj_type) = storage.get_typed(&current).map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        match expected {
            Some(target) if obj_type == target => return Ok(current),
            None if obj_type != ObjectType::Tag => return Ok(current),
            Some(ObjectType::Tree) if obj_type == ObjectType::Commit => {
                let commit = Commit::from_bytes(&data, current).map_err(|error| {
                    CliError::fatal(format!(
                        "tree-ish '{display_name}' is corrupt: failed to parse commit {current}: {error}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                let tree_id = commit.tree_id;
                let (_, tree_type) = storage.get_typed(&tree_id).map_err(|error| {
                    CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                if tree_type != ObjectType::Tree {
                    return Err(CliError::fatal(format!(
                        "tree-ish '{display_name}' is corrupt: commit {current} references non-tree {tree_id}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                return Ok(tree_id);
            }
            _ if obj_type == ObjectType::Tag => {
                let tag = Tag::from_bytes(&data, current).map_err(|error| {
                    CliError::fatal(format!(
                        "tree-ish '{display_name}' is corrupt: failed to parse tag {current}: {error}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                current = tag.object_hash;
            }
            Some(target) => {
                return Err(invalid_tree_ish_err(
                    display_name,
                    format!("object {current} is a {obj_type}, expected {target}"),
                ));
            }
            None => return Ok(current),
        }
    }
}

async fn resolve_rev_atom_readonly(
    scope: &PinnedRequestScope,
    atom: &str,
    storage: &ReadTreeObjectStore,
    display_name: &str,
) -> CliResult<(ObjectHash, Option<String>)> {
    let git_store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

    let parse_ref_oid = |raw: &str, name: String| {
        crate::internal::object_format::parse_repo_oid(&raw.to_ascii_lowercase())
            .map(|oid| (oid, Some(name)))
            .map_err(|error| {
                CliError::fatal(format!(
                    "tree-ish '{display_name}' is corrupt: invalid object id '{raw}': {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })
    };

    if atom == "HEAD" || atom == "@" {
        let key = RefKey::LocalHead {
            worktree_id: scope.scope.worktree_id().map(str::to_string),
        };
        let target = git_store.get_ref(&key).await.map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        return match target {
            Some(RefTarget::Direct(hex)) => parse_ref_oid(&hex, "HEAD".into()),
            Some(RefTarget::Symbolic(branch)) => {
                let branch_target = git_store
                    .get_ref(&RefKey::LocalBranch { name: branch })
                    .await
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "failed to read tree-ish '{display_name}': {error}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                match branch_target {
                    Some(RefTarget::Direct(hex)) => parse_ref_oid(&hex, "HEAD".into()),
                    _ => Err(invalid_tree_ish_err(display_name, "HEAD is unborn")),
                }
            }
            None => Err(invalid_tree_ish_err(display_name, "HEAD is unborn")),
        };
    }

    if let Some(branch) = atom.strip_prefix("refs/heads/") {
        if let Some(RefTarget::Direct(hex)) = git_store
            .get_ref(&RefKey::LocalBranch {
                name: branch.to_string(),
            })
            .await
            .map_err(|error| {
                CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        {
            return parse_ref_oid(&hex, atom.into());
        }
        return Err(invalid_tree_ish_err(
            display_name,
            format!("invalid reference: {atom}"),
        ));
    }

    if let Some(tag) = atom.strip_prefix("refs/tags/") {
        if let Some(RefTarget::Direct(hex)) = git_store
            .get_ref(&RefKey::Tag {
                name: tag.to_string(),
            })
            .await
            .map_err(|error| {
                CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        {
            return parse_ref_oid(&hex, atom.into());
        }
        return Err(invalid_tree_ish_err(
            display_name,
            format!("invalid reference: {atom}"),
        ));
    }

    if let Some(rest) = atom.strip_prefix("refs/remotes/") {
        if let Some((remote, branch)) = rest.split_once('/')
            && let Some(RefTarget::Direct(hex)) = git_store
                .get_ref(&RefKey::RemoteBranch {
                    remote: remote.to_string(),
                    name: branch.to_string(),
                })
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        {
            return parse_ref_oid(&hex, atom.into());
        }
        return Err(invalid_tree_ish_err(
            display_name,
            format!("invalid reference: {atom}"),
        ));
    }

    // Try refs in Git's standard lookup order (tag, local branch, remote-tracking).
    if let Some(RefTarget::Direct(hex)) = git_store
        .get_ref(&RefKey::Tag {
            name: atom.to_string(),
        })
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
    {
        return parse_ref_oid(&hex, format!("refs/tags/{atom}"));
    }

    if let Some(RefTarget::Direct(hex)) = git_store
        .get_ref(&RefKey::LocalBranch {
            name: atom.to_string(),
        })
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
    {
        return parse_ref_oid(&hex, format!("refs/heads/{atom}"));
    }

    if let Some((remote, branch)) = atom.split_once('/')
        && let Some(RefTarget::Direct(hex)) = git_store
            .get_ref(&RefKey::RemoteBranch {
                remote: remote.to_string(),
                name: branch.to_string(),
            })
            .await
            .map_err(|error| {
                CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
    {
        return parse_ref_oid(&hex, format!("refs/remotes/{atom}"));
    }

    // Full or abbreviated hex OID lookup in local object storage (never touches DB).
    let expected_hex = get_hash_kind().hex_len();
    if atom.len() == expected_hex && atom.bytes().all(|b| b.is_ascii_hexdigit()) {
        let oid = crate::internal::object_format::parse_repo_oid(&atom.to_ascii_lowercase())
            .map_err(|error| invalid_tree_ish_err(display_name, error))?;
        let exists = storage.exist_checked(&oid).map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if exists {
            return Ok((oid, None));
        }
        return Err(invalid_tree_ish_err(
            display_name,
            format!("invalid reference: {atom}"),
        ));
    }

    if (4..expected_hex).contains(&atom.len()) && atom.bytes().all(|b| b.is_ascii_hexdigit()) {
        let lower = atom.to_ascii_lowercase();
        let candidates = storage.search_checked(&lower).await.map_err(|error| {
            CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        return match candidates.as_slice() {
            [only] => Ok((*only, None)),
            [] => Err(invalid_tree_ish_err(
                display_name,
                format!("invalid reference: {atom}"),
            )),
            many => {
                let mut sorted: Vec<ObjectHash> = many.to_vec();
                sorted.sort_by_key(ToString::to_string);
                sorted.dedup();
                let mut details = Vec::with_capacity(sorted.len());
                for oid in sorted {
                    let object_type = storage.get_object_type(&oid).unwrap_or(ObjectType::Blob);
                    let full = oid.to_string();
                    let abbrev_len = full.len().min(7.max(atom.len() + 1));
                    details.push(util::AmbiguousCandidate {
                        oid,
                        object_type,
                        abbrev: full[..abbrev_len].to_string(),
                    });
                }
                Err(util::ambiguous_short_oid_error(atom, &details))
            }
        };
    }

    Err(invalid_tree_ish_err(
        display_name,
        format!("invalid reference: {atom}"),
    ))
}

async fn resolve_reflog_readonly(
    scope: &PinnedRequestScope,
    name: &str,
    index: usize,
    storage: &ReadTreeObjectStore,
    display_name: &str,
) -> CliResult<ObjectHash> {
    use crate::internal::reflog::Reflog;

    let read_error = |error: String| {
        CliError::fatal(format!("failed to read reflog '{name}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    };
    let entries = match crate::storage::runtime::detect_repo_backend(&scope.storage)
        .map_err(|e| read_error(e.to_string()))?
    {
        StorageBackendKind::Sqlite => {
            let db = crate::internal::db::open_database_readonly_without_migrations(
                &scope.storage.join(util::DATABASE),
            )
            .await
            .map_err(|e| read_error(e.to_string()))?;
            Reflog::find_all_for_scope(&db, name, &scope.scope).await
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                .await
                .map_err(|e| read_error(e.to_string()))?;
            Reflog::find_all_for_scope_with_store(&*store, name, &scope.scope).await
        }
    }
    .map_err(|e| read_error(e.to_string()))?;
    let entry = entries.get(index).ok_or_else(|| {
        invalid_tree_ish_err(
            display_name,
            format!("reflog entry '{name}@{{{index}}}' does not exist"),
        )
    })?;
    let oid = crate::internal::object_format::parse_repo_oid(&entry.new_oid).map_err(|e| {
        CliError::fatal(format!("invalid reflog object id: {e}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    storage
        .get_object_type(&oid)
        .map_err(|e| invalid_tree_ish_err(display_name, e))?;
    Ok(oid)
}

async fn resolve_rev_expr_readonly(
    scope: &PinnedRequestScope,
    expr: &str,
    storage: &ReadTreeObjectStore,
    display_name: &str,
) -> CliResult<ObjectHash> {
    if expr.is_empty() {
        return Err(invalid_tree_ish_err(display_name, "empty revision"));
    }
    let op_idx = first_rev_operator_readonly(expr).unwrap_or(expr.len());
    let base = &expr[..op_idx];
    let mut rest = &expr[op_idx..];
    let (atom, mut selectors) = base.split_at(base.find("@{").unwrap_or(base.len()));
    let (mut current, reflog) = if atom.is_empty() && !selectors.is_empty() {
        let store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
            .await
            .map_err(|e| invalid_tree_ish_err(display_name, e))?;
        let key = RefKey::LocalHead {
            worktree_id: scope.scope.worktree_id().map(str::to_string),
        };
        let Some(RefTarget::Symbolic(branch)) = store
            .get_ref(&key)
            .await
            .map_err(|e| invalid_tree_ish_err(display_name, e))?
        else {
            return Err(invalid_tree_ish_err(display_name, "HEAD is detached"));
        };
        resolve_rev_atom_readonly(
            scope,
            &format!("refs/heads/{branch}"),
            storage,
            display_name,
        )
        .await?
    } else {
        resolve_rev_atom_readonly(scope, atom, storage, display_name).await?
    };
    if !selectors.is_empty() {
        let name = reflog
            .as_deref()
            .ok_or_else(|| invalid_tree_ish_err(display_name, "expected a reference"))?;
        let kind = storage
            .get_object_type(&current)
            .map_err(|e| invalid_tree_ish_err(display_name, e))?;
        if !name.starts_with("refs/tags/") && kind != ObjectType::Commit {
            return Err(invalid_tree_ish_err(
                display_name,
                "reference does not name a commit",
            ));
        }
        while !selectors.is_empty() {
            let invalid = || invalid_tree_ish_err(display_name, "invalid numeric reflog selector");
            let (digits, tail) = selectors
                .strip_prefix("@{")
                .and_then(|s| s.split_once('}'))
                .ok_or_else(invalid)?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            let index = digits.parse::<usize>().map_err(|_| invalid())?;
            current = resolve_reflog_readonly(scope, name, index, storage, display_name).await?;
            selectors = tail;
        }
    }

    while !rest.is_empty() {
        if let Some(after_caret) = rest.strip_prefix("^{") {
            let Some(close) = after_caret.find('}') else {
                return Err(invalid_tree_ish_err(
                    display_name,
                    format!("unclosed peel syntax in '{expr}'"),
                ));
            };
            let target = &after_caret[..close];
            rest = &after_caret[close + 1..];
            let expected = match target {
                "" => None,
                "tree" => Some(ObjectType::Tree),
                "commit" => Some(ObjectType::Commit),
                "tag" => Some(ObjectType::Tag),
                "blob" => Some(ObjectType::Blob),
                other => {
                    return Err(invalid_tree_ish_err(
                        display_name,
                        format!("unsupported peel target '^{{{other}}}'"),
                    ));
                }
            };
            current = peel_object_readonly(storage, current, expected, display_name)?;
        } else if let Some(after_caret) = rest.strip_prefix('^') {
            let digits_len = after_caret
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            let index: usize = if digits_len == 0 {
                1
            } else {
                after_caret[..digits_len].parse::<usize>().map_err(|_| {
                    invalid_tree_ish_err(display_name, format!("invalid parent index in '{expr}'"))
                })?
            };
            rest = &after_caret[digits_len..];
            let commit_id =
                peel_object_readonly(storage, current, Some(ObjectType::Commit), display_name)?;
            if index == 0 {
                current = commit_id;
            } else {
                let (data, _) = storage.get_typed(&commit_id).map_err(|error| {
                    CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                let commit = Commit::from_bytes(&data, commit_id).map_err(|error| {
                    CliError::fatal(format!("tree-ish '{display_name}' is corrupt: {error}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                current = *commit.parent_commit_ids.get(index - 1).ok_or_else(|| {
                    invalid_tree_ish_err(
                        display_name,
                        format!("commit {commit_id} has no parent #{index}"),
                    )
                })?;
            }
        } else if let Some(after_tilde) = rest.strip_prefix('~') {
            let digits_len = after_tilde
                .bytes()
                .take_while(|b| b.is_ascii_digit())
                .count();
            let steps: usize = if digits_len == 0 {
                1
            } else {
                after_tilde[..digits_len].parse::<usize>().map_err(|_| {
                    invalid_tree_ish_err(
                        display_name,
                        format!("invalid ancestor count in '{expr}'"),
                    )
                })?
            };
            rest = &after_tilde[digits_len..];
            current =
                peel_object_readonly(storage, current, Some(ObjectType::Commit), display_name)?;
            for _ in 0..steps {
                let (data, _) = storage.get_typed(&current).map_err(|error| {
                    CliError::fatal(format!("failed to read tree-ish '{display_name}': {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                let commit = Commit::from_bytes(&data, current).map_err(|error| {
                    CliError::fatal(format!("tree-ish '{display_name}' is corrupt: {error}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                current = *commit.parent_commit_ids.first().ok_or_else(|| {
                    invalid_tree_ish_err(
                        display_name,
                        format!("commit {current} has no first parent"),
                    )
                })?;
            }
        } else {
            return Err(invalid_tree_ish_err(
                display_name,
                format!("unexpected syntax '{rest}'"),
            ));
        }
    }

    Ok(current)
}

pub(crate) async fn resolve_object_spec_readonly(
    scope: &PinnedRequestScope,
    spec: &str,
    storage: &ReadTreeObjectStore,
) -> CliResult<ObjectHash> {
    if spec.starts_with(":/") {
        return Err(CliError::fatal(format!(
            "revision syntax '{spec}' is not supported in read-only dry-run mode"
        ))
        .with_stable_code(StableErrorCode::Unsupported));
    }
    if spec.starts_with(':') {
        return util::resolve_index_path_at_typed(spec, &scope.gitdir.join("index"))
            .map(|object| object.id)
            .map_err(|e| invalid_tree_ish_err(spec, e));
    }
    if let Some((rev_part, sub_path)) = util::split_tree_path_spec(spec) {
        let root_obj = resolve_rev_expr_readonly(scope, rev_part, storage, spec).await?;
        let mut current_tree =
            peel_object_readonly(storage, root_obj, Some(ObjectType::Tree), spec)?;
        if sub_path.is_empty() {
            return Ok(current_tree);
        }
        for segment in sub_path.split('/') {
            if matches!(segment, "" | "." | "..") {
                return Err(invalid_tree_ish_err(spec, "invalid tree path"));
            }
            let (data, obj_type) = storage.get_typed(&current_tree).map_err(|error| {
                CliError::fatal(format!("failed to read tree-ish '{spec}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if obj_type != ObjectType::Tree {
                return Err(invalid_tree_ish_err(
                    spec,
                    format!("'{segment}' is not under a tree"),
                ));
            }
            let tree = Tree::from_bytes(&data, current_tree).map_err(|error| {
                CliError::fatal(format!("tree-ish '{spec}' is corrupt: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            let item = tree
                .tree_items
                .iter()
                .find(|entry| entry.name == segment)
                .ok_or_else(|| {
                    invalid_tree_ish_err(spec, format!("path '{sub_path}' does not exist"))
                })?;
            current_tree = item.id;
        }
        storage
            .get_object_type(&current_tree)
            .map_err(|e| invalid_tree_ish_err(spec, e))?;
        return Ok(current_tree);
    }

    resolve_rev_expr_readonly(scope, spec, storage, spec).await
}

async fn resolve_tree_ish_readonly(
    scope: &PinnedRequestScope,
    tree_ish: &str,
    storage: &ReadTreeObjectStore,
) -> CliResult<ObjectHash> {
    // Dry-run must never fall back to writable `resolve_tree_ish`, which can
    // open SQLite read-write or initialize writable remote storage.
    let obj = resolve_object_spec_readonly(scope, tree_ish, storage).await?;
    peel_object_readonly(storage, obj, Some(ObjectType::Tree), tree_ish)
}

pub(crate) async fn resolve_tree_ish(tree_ish: &str) -> CliResult<ObjectHash> {
    util::resolve_tree_ish_typed(tree_ish)
        .await
        .map_err(|error| match error {
            util::CommitBaseError::HeadUnborn | util::CommitBaseError::InvalidReference(_) => {
                CliError::fatal(format!("not a valid tree-ish '{tree_ish}': {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            util::CommitBaseError::Ambiguous { name, candidates } => {
                util::ambiguous_short_oid_error(&name, &candidates)
            }
            util::CommitBaseError::ReadFailure(detail) => {
                CliError::fatal(format!("failed to read tree-ish '{tree_ish}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            util::CommitBaseError::CorruptReference(detail) => {
                CliError::fatal(format!("tree-ish '{tree_ish}' is corrupt: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_write_op_stores_metadata_only_without_blob_body() {
        // Ensure `WorktreeWriteOp` holds only `(path, oid, mode)` metadata —
        // no `Vec<u8>` blob body buffered across the target tree.
        let op = WorktreeWriteOp {
            path: "a.txt".to_string(),
            oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"hello"),
            mode: 0o100644,
        };
        assert_eq!(op.path, "a.txt");
        assert_eq!(op.mode, 0o100644);
        assert!(
            std::mem::size_of::<WorktreeWriteOp>()
                <= std::mem::size_of::<String>()
                    + std::mem::size_of::<ObjectHash>()
                    + std::mem::size_of::<u64>(),
            "WorktreeWriteOp must not grow with an embedded blob buffer"
        );
    }

    #[cfg(unix)]
    #[test]
    fn beneath_worktree_ops_never_follow_symlink_escape_on_write_unlink_dir_remove_or_rollback() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let worktree = tempfile::tempdir().expect("worktree tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, b"DO-NOT-TOUCH").expect("write outside secret");
        let outside_mode_before = fs::metadata(outside.path())
            .expect("outside meta")
            .permissions()
            .mode()
            & 0o7777;

        let root_fd = beneath::open_root(worktree.path()).expect("open worktree root");

        // 1. `ensure_dir_chain_beneath` replaces an escaping symlink ancestor
        //    instead of creating subdirectories outside the worktree.
        symlink(outside.path(), worktree.path().join("escape_dir")).expect("symlink escape_dir");
        let sub_fd = ensure_dir_chain_beneath(&root_fd, Path::new("escape_dir/sub"))
            .expect("replace symlink with real dir chain");
        drop(sub_fd);
        assert!(
            !outside.path().join("sub").exists(),
            "ensure_dir_chain_beneath must never create dirs outside worktree"
        );
        assert!(
            !fs::symlink_metadata(worktree.path().join("escape_dir"))
                .expect("meta")
                .file_type()
                .is_symlink()
        );
        assert!(worktree.path().join("escape_dir/sub").is_dir());

        // 2. `unlink_file_or_symlink_beneath` unlinks a symlink leaf inside the
        //    worktree without touching the external target.
        symlink(&secret, worktree.path().join("escape_lnk")).expect("symlink escape_lnk");
        unlink_file_or_symlink_beneath(&root_fd, Path::new("escape_lnk"))
            .expect("unlink symlink leaf");
        assert!(fs::symlink_metadata(worktree.path().join("escape_lnk")).is_err());
        assert_eq!(fs::read(&secret).expect("read secret"), b"DO-NOT-TOUCH");

        // 3. `remove_dir_tree_beneath` removes a dir containing a symlink to
        //    `outside` without descending into or deleting anything in `outside`.
        fs::create_dir_all(worktree.path().join("victim/nested")).expect("mkdir victim");
        symlink(outside.path(), worktree.path().join("victim/nested/ext")).expect("symlink ext");
        remove_dir_tree_beneath(&root_fd, Path::new("victim")).expect("remove victim dir");
        assert!(!worktree.path().join("victim").exists());
        assert_eq!(fs::read(&secret).expect("read secret"), b"DO-NOT-TOUCH");

        // 4. `fchmod_dir_beneath` rejects a symlinked directory instead of
        //    modifying permissions outside the worktree.
        symlink(outside.path(), worktree.path().join("chmod_escape"))
            .expect("symlink chmod_escape");
        assert!(
            fchmod_dir_beneath(&root_fd, Path::new("chmod_escape"), 0o700).is_err(),
            "fchmod_dir_beneath must reject symlink escape"
        );
        let outside_mode_after = fs::metadata(outside.path())
            .expect("outside meta after")
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(outside_mode_after, outside_mode_before);

        // 5. `write_regular_file_stream_atomic_in_dir` rejects an existing
        //    symlink leaf and never writes through it.
        symlink(&secret, worktree.path().join("write_escape")).expect("symlink write_escape");
        let mut payload = io::Cursor::new(b"EVIL".to_vec());
        assert!(
            write_regular_file_stream_atomic_in_dir(
                &root_fd,
                OsStr::new("write_escape"),
                &mut payload,
                RegularFileMode::UmaskAware {
                    #[cfg(unix)]
                    executable: false
                },
            )
            .is_err(),
            "atomic beneath writer must refuse symlink leaf"
        );
        assert_eq!(fs::read(&secret).expect("read secret"), b"DO-NOT-TOUCH");

        // 6. Rollback after a concurrent swap of an ancestor dir with an escaping
        //    symlink replaces the symlink cleanly inside `worktree` and NEVER
        //    writes into `outside`.
        let spool_parent = tempfile::tempdir().expect("spool parent");
        fs::create_dir_all(worktree.path().join("rb_dir")).expect("mkdir rb_dir");
        fs::write(worktree.path().join("rb_dir/orig.txt"), b"original-data").expect("write orig");
        let plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "rb_dir/orig.txt".to_string(),
                oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"new"),
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        let state = capture_worktree_rollback_state(&root_fd, spool_parent.path(), &plan)
            .expect("capture rollback state");
        // Simulate attacker swapping `rb_dir` with symlink -> `outside` before rollback!
        fs::remove_dir_all(worktree.path().join("rb_dir")).expect("rm rb_dir");
        symlink(outside.path(), worktree.path().join("rb_dir")).expect("plant rb_dir symlink");

        let failures = rollback_worktree(&root_fd, &state);
        assert!(
            failures.is_empty(),
            "rollback must safely replace swapped symlink ancestor: {failures:?}"
        );
        assert!(
            !outside.path().join("orig.txt").exists(),
            "rollback must NEVER write into symlink target outside worktree"
        );
        assert_eq!(
            fs::read(worktree.path().join("rb_dir/orig.txt")).expect("read restored"),
            b"original-data"
        );
        assert_eq!(fs::read(&secret).expect("read secret"), b"DO-NOT-TOUCH");
    }

    #[test]
    fn readonly_remote_object_store_uses_ephemeral_cache_without_writing_local_objects() {
        use flate2::{Compression, write::ZlibEncoder};
        use git_internal::internal::object::tree::{TreeItem, TreeItemMode};
        use object_store::ObjectStoreExt;

        let repo_storage = tempfile::tempdir().expect("repo storage tempdir");
        let local_objects = repo_storage.path().join("objects");
        assert!(!local_objects.exists());

        let blob_body = b"remote-only-blob-payload\n";
        let blob_oid = ObjectHash::from_type_and_data(ObjectType::Blob, blob_body);
        let tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob_oid,
            "remote.txt".to_string(),
        )])
        .expect("build tree");
        let tree_data = tree.to_data().expect("serialize tree");
        let tree_oid = tree.id;

        let compress_loose = |kind: &str, body: &[u8]| -> Vec<u8> {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            write!(enc, "{kind} {}\0", body.len()).expect("header");
            enc.write_all(body).expect("body");
            enc.finish().expect("finish zlib")
        };

        let in_mem = Arc::new(object_store::memory::InMemory::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        rt.block_on(async {
            for (oid, kind, body) in [
                (blob_oid, "blob", blob_body.as_slice()),
                (tree_oid, "tree", tree_data.as_slice()),
            ] {
                let hex = oid.to_string();
                let key = object_store::path::Path::from(format!("{}/{}", &hex[..2], &hex[2..]));
                let compressed = compress_loose(kind, body);
                in_mem
                    .put(&key, bytes::Bytes::from(compressed).into())
                    .await
                    .expect("put remote object");
            }
        });

        let remote = RemoteStorage::new(in_mem);
        let ro_remote = ReadOnlyRemoteObjectStore::new(
            repo_storage.path(),
            local_objects.clone(),
            remote,
            DEFAULT_STORAGE_THRESHOLD_BYTES,
            DEFAULT_CACHE_SIZE_BYTES,
        )
        .expect("create readonly remote store");
        let ephemeral_path = ro_remote.ephemeral_cache_path().to_path_buf();
        assert!(ephemeral_path.exists());
        assert!(
            !ephemeral_path.starts_with(repo_storage.path()),
            "ephemeral cache must live outside .libra/"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&ephemeral_path)
                .expect("ephemeral meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "ephemeral cache dir must be private 0o700");
        }

        let store = ReadTreeObjectStore::ReadOnlyRemote(ro_remote);
        let index = tree_plumbing::read_tree_into_index_with_reader(&tree_oid, &store)
            .expect("expand remote-only tree read-only");
        assert!(index.get("remote.txt", 0).is_some());
        store
            .preflight_blob_header(&blob_oid, "remote.txt", MAX_NON_LOOSE_BLOB_BYTES)
            .expect("preflight remote-only blob");
        let (fetched_body, fetched_type) = store.get_typed(&blob_oid).expect("fetch remote blob");
        assert_eq!(fetched_type, ObjectType::Blob);
        assert_eq!(fetched_body, blob_body);

        // Zero writes to `.libra/objects`!
        assert!(
            !local_objects.exists(),
            "read-only remote dry-run storage must NEVER create or write into .libra/objects/"
        );

        // Dropping the store removes the ephemeral cache directory automatically.
        drop(store);
        assert!(
            !ephemeral_path.exists(),
            "ephemeral cache dir must be cleaned up when dry-run store drops"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_spool_uses_0o700_dir_restores_large_files_and_subtrees_and_cleans_up_on_drop() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let worktree = tempfile::tempdir().expect("worktree tempdir");
        let spool_parent = tempfile::tempdir().expect("spool parent tempdir");
        let big_payload: Vec<u8> = (0..(256 * 1024))
            .map(|i| ((i * 11 + 5) % 251) as u8)
            .collect();
        fs::write(worktree.path().join("big.bin"), &big_payload).expect("write big.bin");
        fs::set_permissions(
            worktree.path().join("big.bin"),
            fs::Permissions::from_mode(0o750),
        )
        .expect("chmod big.bin");

        fs::create_dir_all(worktree.path().join("sub/nested")).expect("mkdir sub/nested");
        fs::write(worktree.path().join("sub/nested/deep.txt"), b"deep-orig\n")
            .expect("write deep.txt");
        fs::set_permissions(
            worktree.path().join("sub/nested/deep.txt"),
            fs::Permissions::from_mode(0o640),
        )
        .expect("chmod deep.txt");
        symlink("../big.bin", worktree.path().join("sub/lnk")).expect("symlink sub/lnk");

        let root_fd = beneath::open_root(worktree.path()).expect("open root");
        let plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![
                WorktreeWriteOp {
                    path: "big.bin".to_string(),
                    oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"replaced"),
                    mode: 0o100644,
                },
                WorktreeWriteOp {
                    path: "sub".to_string(),
                    oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"now-file"),
                    mode: 0o100644,
                },
            ],
            stats: PlanStats::default(),
        };

        let state = capture_worktree_rollback_state(&root_fd, spool_parent.path(), &plan)
            .expect("capture rollback state");
        let spool_dir_path = state
            ._spool_dir
            .as_ref()
            .expect("spool dir must exist")
            .path()
            .to_path_buf();
        assert_eq!(
            fs::metadata(&spool_dir_path)
                .expect("spool meta")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "rollback spool directory must have 0o700 permissions"
        );
        match state.nodes.get(Path::new("big.bin")) {
            Some(FsNodeSnapshot::RegularFile { spool_path, mode }) => {
                assert_eq!(*mode, 0o750);
                assert!(spool_path.starts_with(&spool_dir_path));
                assert_eq!(
                    fs::metadata(spool_path)
                        .expect("spool file meta")
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600,
                    "spooled backup file must have 0o600 permissions"
                );
            }
            other => panic!("expected spooled RegularFile for big.bin, got {other:?}"),
        }

        // Clobber worktree: overwrite `big.bin` and turn `sub` dir into a file.
        fs::write(worktree.path().join("big.bin"), b"clobbered").expect("clobber big.bin");
        fs::remove_dir_all(worktree.path().join("sub")).expect("rm sub");
        fs::write(worktree.path().join("sub"), b"now-a-file").expect("replace sub with file");

        let failures = rollback_worktree(&root_fd, &state);
        assert!(failures.is_empty(), "rollback failures: {failures:?}");
        assert_eq!(
            fs::read(worktree.path().join("big.bin")).expect("read big.bin"),
            big_payload
        );
        assert_eq!(
            fs::metadata(worktree.path().join("big.bin"))
                .expect("big.bin meta")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            fs::read(worktree.path().join("sub/nested/deep.txt")).expect("read deep.txt"),
            b"deep-orig\n"
        );
        assert_eq!(
            fs::metadata(worktree.path().join("sub/nested/deep.txt"))
                .expect("deep.txt meta")
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::read_link(worktree.path().join("sub/lnk")).expect("readlink sub/lnk"),
            PathBuf::from("../big.bin")
        );

        drop(state);
        assert!(
            !spool_dir_path.exists(),
            "0o700 rollback spool directory must be removed on drop"
        );
    }

    #[test]
    fn rollback_snapshot_enforces_entry_and_depth_caps() {
        let worktree = tempfile::tempdir().expect("worktree");
        let spool_parent = tempfile::tempdir().expect("spool");
        fs::create_dir_all(worktree.path().join("box/a/b/c")).expect("mkdir deep");
        for i in 0..8 {
            fs::write(worktree.path().join(format!("box/f{i}.txt")), b"x").expect("write");
        }
        let root_fd = beneath::open_root(worktree.path()).expect("open root");
        let plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "box".to_string(),
                oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"file"),
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };

        let entry_err = capture_worktree_rollback_state_with_limits(
            &root_fd,
            spool_parent.path(),
            &plan,
            4,
            100,
        )
        .expect_err("entry cap must fail snapshot");
        assert!(
            entry_err.to_string().contains("entry limit"),
            "unexpected error: {entry_err}"
        );

        let depth_err = capture_worktree_rollback_state_with_limits(
            &root_fd,
            spool_parent.path(),
            &plan,
            1000,
            2,
        )
        .expect_err("depth cap must fail snapshot");
        assert!(
            depth_err.to_string().contains("depth"),
            "unexpected error: {depth_err}"
        );
    }

    #[test]
    fn loose_blob_verifying_reader_streams_valid_and_rejects_corrupt_before_publish() {
        use flate2::{Compression, write::ZlibEncoder};

        let dir = tempfile::tempdir().expect("tempdir");
        let payload: Vec<u8> = (0..(160 * 1024))
            .map(|i| ((i * 3 + 7) % 251) as u8)
            .collect();
        let oid = ObjectHash::from_type_and_data(ObjectType::Blob, &payload);

        let write_loose = |path: &Path, body: &[u8]| {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            write!(enc, "blob {}\0", body.len()).expect("header");
            enc.write_all(body).expect("body");
            fs::write(path, enc.finish().expect("finish")).expect("write loose");
        };

        let valid_path = dir.path().join("valid");
        write_loose(&valid_path, &payload);
        let mut reader = LooseBlobVerifyingReader::open(&valid_path, oid)
            .expect("open valid")
            .expect("exists");
        let mut out = Vec::new();
        reader.read_to_end(&mut out).expect("stream valid blob");
        assert_eq!(out, payload);

        // Corrupt body with same declared length -> hash mismatch detected at EOF.
        let mut bad_payload = payload.clone();
        bad_payload[100_000] ^= 0xFF;
        let corrupt_path = dir.path().join("corrupt");
        write_loose(&corrupt_path, &bad_payload);
        let mut bad_reader = LooseBlobVerifyingReader::open(&corrupt_path, oid)
            .expect("open corrupt header")
            .expect("exists");
        let mut sink = Vec::new();
        let err = bad_reader
            .read_to_end(&mut sink)
            .expect_err("corrupt loose blob must fail integrity verification");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("integrity check"));
    }

    #[test]
    fn case_insensitive_plan_collisions_rejects_direct_and_file_dir_conflicts() {
        // Direct case collision (`Readme` vs `README`).
        let direct_err =
            validate_case_insensitive_plan_collisions(["Readme", "src/lib.rs", "README"])
                .expect_err("direct case collision must be rejected");
        assert!(
            direct_err.contains("Readme") && direct_err.contains("README"),
            "unexpected error: {direct_err}"
        );

        // Case-insensitive file/directory collision (`dir` before `Dir/child`).
        let file_then_dir_err = validate_case_insensitive_plan_collisions(["dir", "Dir/child"])
            .expect_err("file vs Dir/child collision must be rejected");
        assert!(
            file_then_dir_err.contains("dir") && file_then_dir_err.contains("Dir/child"),
            "unexpected error: {file_then_dir_err}"
        );

        // Reverse order (`Dir/child` before `dir`).
        let dir_then_file_err = validate_case_insensitive_plan_collisions(["Dir/child", "dir"])
            .expect_err("Dir/child vs dir collision must be rejected");
        assert!(
            dir_then_file_err.contains("dir") && dir_then_file_err.contains("Dir/child"),
            "unexpected error: {dir_then_file_err}"
        );

        // Nested file/directory collision (`a/b` vs `A/B/c/d`).
        let nested_err = validate_case_insensitive_plan_collisions(["a/b", "A/B/c/d"])
            .expect_err("nested case-insensitive file/dir collision must be rejected");
        assert!(
            nested_err.contains("a/b") && nested_err.contains("A/B/c/d"),
            "unexpected error: {nested_err}"
        );

        // On Windows, `RtlUpcaseUnicodeChar` / NTFS `$UpCase` maps U+03C2 to
        // U+03C2, so `σ.txt` and `ς.txt` remain distinct on NTFS.
        #[cfg(not(windows))]
        {
            // Greek sigma / final sigma (`σ` U+03C3 vs `ς` U+03C2) both fold to
            // `Σ` in the non-Windows ordinal case key used by the tests.
            let sigma_err = validate_case_insensitive_plan_collisions(["dir/σ.txt", "dir/ς.txt"])
                .expect_err("Greek sigma/final-sigma collision must be rejected");
            assert!(
                sigma_err.contains("dir/σ.txt") && sigma_err.contains("dir/ς.txt"),
                "unexpected error: {sigma_err}"
            );
            let sigma_dir_err = validate_case_insensitive_plan_collisions(["σ", "ς/child.txt"])
                .expect_err("Greek sigma/final-sigma file/dir collision must be rejected");
            assert!(
                sigma_dir_err.contains("σ") && sigma_dir_err.contains("ς/child.txt"),
                "unexpected error: {sigma_dir_err}"
            );
        }

        // Under Windows `RtlUpcaseUnicodeChar`, U+03C3 and U+03A3 both fold to
        // U+03A3 (`Σ`).
        #[cfg(windows)]
        {
            let sigma_err = validate_case_insensitive_plan_collisions(["dir/σ.txt", "dir/Σ.txt"])
                .expect_err("Greek sigma/uppercase-sigma collision must be rejected");
            assert!(
                sigma_err.contains("dir/σ.txt") && sigma_err.contains("dir/Σ.txt"),
                "unexpected error: {sigma_err}"
            );
            let sigma_dir_err = validate_case_insensitive_plan_collisions(["σ", "Σ/child.txt"])
                .expect_err("Greek sigma/uppercase-sigma file/dir collision must be rejected");
            assert!(
                sigma_dir_err.contains("σ") && sigma_dir_err.contains("Σ/child.txt"),
                "unexpected error: {sigma_dir_err}"
            );
        }

        // Non-colliding paths (including duplicate identical path) must succeed.
        validate_case_insensitive_plan_collisions(["Readme", "Readme", "dir/a.txt", "dir/b.txt"])
            .expect("non-colliding paths must pass");
    }

    #[test]
    fn non_loose_blob_cap_rejects_oversized_packed_and_remote_before_write_while_loose_streams() {
        use flate2::{Compression, write::ZlibEncoder};
        use object_store::ObjectStoreExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let worktree = temp.path().join("wt");
        let objects_dir = temp.path().join("objects");
        let pack_dir = objects_dir.join("pack");
        fs::create_dir_all(&worktree).expect("mkdir worktree");
        fs::create_dir_all(&pack_dir).expect("mkdir pack");

        // Install a real OFS_DELTA packfile containing blob `1b59abc0…` whose
        // conservative delta reconstruction load_cost exceeds 10 KiB.
        let pack = pack_dir.join("ofs-delta-sha1.pack");
        let idx = pack.with_extension("idx");
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/packs/ofs-delta-sha1.pack");
        fs::copy(&fixture, &pack).expect("copy pack fixture");
        crate::command::index_pack::build_index_v1(
            pack.to_str().expect("utf8 pack path"),
            idx.to_str().expect("utf8 idx path"),
        )
        .expect("build pack v1 index");

        let packed_oid = crate::internal::object_format::parse_repo_oid(
            "1b59abc09609574e73330d56815f04ebb4d9bd72",
        )
        .expect("parse packed OFS_DELTA oid");

        let client = ClientStorage::try_init_local(objects_dir.clone()).expect("init local store");
        let loose_payload = vec![b'L'; 1024];
        let loose_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &loose_payload);
        client
            .put(&loose_oid, &loose_payload, ObjectType::Blob)
            .expect("store loose blob");
        let storage = ReadTreeObjectStore::Client(client);
        let root_fd = beneath::open_root(&worktree).expect("open root");
        let old_index = Index::new();

        // 1. Loose blob (1024 B) > non-loose limit (128 B): SUCCEEDS because
        //    local loose blobs stream in O(1) RAM via `LooseBlobVerifyingReader`.
        let mut loose_target = Index::new();
        loose_target.add(IndexEntry::new_from_blob(
            "loose.bin".to_string(),
            loose_oid,
            0,
        ));
        let loose_plan = build_worktree_update_plan_with_non_loose_limit(
            &root_fd,
            UpdateMode::Reset,
            &old_index,
            None,
            &loose_target,
            None,
            &storage,
            128,
        )
        .expect("local loose blob larger than non-loose cap must still stream cleanly");
        assert_eq!(loose_plan.to_write.len(), 1);

        // 2. Packed OFS_DELTA blob (> 10 KiB load cost) > non-loose limit (1024 B):
        //    FAILS CLOSED during preflight BEFORE any worktree mutation!
        let mut packed_target = Index::new();
        packed_target.add(IndexEntry::new_from_blob(
            "a_first_loose.bin".to_string(),
            loose_oid,
            0,
        ));
        packed_target.add(IndexEntry::new_from_blob(
            "b_packed_delta.bin".to_string(),
            packed_oid,
            0,
        ));
        let packed_err = build_worktree_update_plan_with_non_loose_limit(
            &root_fd,
            UpdateMode::Reset,
            &old_index,
            None,
            &packed_target,
            None,
            &storage,
            1024,
        )
        .expect_err("oversized packed blob must fail closed in preflight");
        assert!(
            packed_err.to_string().contains("exceeding read-tree limit"),
            "unexpected packed cap error: {packed_err}"
        );
        assert!(
            !worktree.join("a_first_loose.bin").exists()
                && !worktree.join("b_packed_delta.bin").exists(),
            "zero worktree writes may happen when preflight rejects oversized packed blob"
        );

        // 3. Packed OFS_DELTA blob within generous limit succeeds cleanly.
        let ok_packed_plan = build_worktree_update_plan_with_non_loose_limit(
            &root_fd,
            UpdateMode::Reset,
            &old_index,
            None,
            &packed_target,
            None,
            &storage,
            MAX_NON_LOOSE_BLOB_BYTES,
        )
        .expect("packed blob within limit must pass preflight");
        assert_eq!(ok_packed_plan.to_write.len(), 2);

        // 4. Remote-only blob > non-loose limit (128 B): FAILS CLOSED in preflight!
        let remote_storage_dir = temp.path().join("remote-repo-storage");
        fs::create_dir_all(&remote_storage_dir).expect("mkdir remote repo storage");
        let remote_body = vec![b'R'; 512];
        let remote_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &remote_body);
        let in_mem = Arc::new(object_store::memory::InMemory::new());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            write!(enc, "blob {}\0", remote_body.len()).expect("header");
            enc.write_all(&remote_body).expect("body");
            let compressed = enc.finish().expect("finish");
            let hex = remote_oid.to_string();
            let key = object_store::path::Path::from(format!("{}/{}", &hex[..2], &hex[2..]));
            in_mem
                .put(&key, bytes::Bytes::from(compressed).into())
                .await
                .expect("put remote blob");
        });
        let ro_remote = ReadOnlyRemoteObjectStore::new(
            &remote_storage_dir,
            remote_storage_dir.join("objects"),
            RemoteStorage::new(in_mem),
            DEFAULT_STORAGE_THRESHOLD_BYTES,
            DEFAULT_CACHE_SIZE_BYTES,
        )
        .expect("create remote store");
        let remote_store = ReadTreeObjectStore::ReadOnlyRemote(ro_remote);
        let mut remote_target = Index::new();
        remote_target.add(IndexEntry::new_from_blob(
            "remote.bin".to_string(),
            remote_oid,
            0,
        ));
        let remote_err = build_worktree_update_plan_with_non_loose_limit(
            &root_fd,
            UpdateMode::Reset,
            &old_index,
            None,
            &remote_target,
            None,
            &remote_store,
            128,
        )
        .expect_err("oversized remote-only blob must fail closed in preflight");
        assert!(
            remote_err.to_string().contains("exceeds"),
            "unexpected remote cap error: {remote_err}"
        );
    }

    #[test]
    fn read_dir_entry_names_pinned_enforces_entry_budget_before_unbounded_listing() {
        let worktree = tempfile::tempdir().expect("worktree");
        let spool_parent = tempfile::tempdir().expect("spool");
        let box_dir = worktree.path().join("box");
        fs::create_dir_all(&box_dir).expect("mkdir box");
        for i in 0..5 {
            fs::write(box_dir.join(format!("f{i}.txt")), b"x").expect("write fixture");
        }

        let root_fd = beneath::open_root(worktree.path()).expect("open root");
        let box_fd = beneath::open_beneath(&root_fd, Path::new("box")).expect("open box");

        // Direct bounded enumeration must fail closed once limit 3 is exceeded.
        let err = read_dir_entry_names_pinned(&box_fd, 3)
            .expect_err("directory with 5 files must fail when budget is 3");
        assert!(
            err.to_string().contains("entry limit"),
            "unexpected error: {err}"
        );

        // Exact limit of 5 succeeds and returns sorted descending names.
        let names = read_dir_entry_names_pinned(&box_fd, 5)
            .expect("directory with 5 files must succeed at budget 5");
        assert_eq!(names.len(), 5);

        // Rollback snapshot with `max_entries = 3` (1 dir + up to 2 children)
        // must fail closed before enumerating all 5 files.
        let plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "box".to_string(),
                oid: ObjectHash::from_type_and_data(ObjectType::Blob, b"file"),
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        let snap_err = capture_worktree_rollback_state_with_limits(
            &root_fd,
            spool_parent.path(),
            &plan,
            3,
            100,
        )
        .expect_err("rollback snapshot with max_entries=3 must fail on 5-file dir");
        assert!(
            snap_err.to_string().contains("entry limit"),
            "unexpected snapshot error: {snap_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn platform_symlink_support_rejects_write_delete_overwrite_ancestor_and_replaced_dir_symlinks()
    {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().expect("worktree");
        let root_fd = beneath::open_root(worktree.path()).expect("open root");
        let dummy_oid = ObjectHash::from_type_and_data(ObjectType::Blob, b"data");

        // Setup existing worktree fixtures: a regular file, a symlink leaf,
        // a symlink ancestor, and a directory containing a symlink.
        fs::write(worktree.path().join("plain.txt"), b"ok").expect("write plain");
        symlink("plain.txt", worktree.path().join("existing_link")).expect("create link");
        symlink("target_dir", worktree.path().join("anc_link")).expect("create anc_link");
        fs::create_dir_all(worktree.path().join("dir_with_link/sub")).expect("mkdir");
        symlink(
            "../plain.txt",
            worktree.path().join("dir_with_link/sub/nested_link"),
        )
        .expect("create nested link");

        // 1. Clean non-symlink plan passes.
        let clean_plan = WorktreeUpdatePlan {
            to_delete: vec!["plain.txt".to_string()],
            to_write: vec![WorktreeWriteOp {
                path: "new.txt".to_string(),
                oid: dummy_oid,
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        validate_platform_symlink_support(&root_fd, &clean_plan)
            .expect("non-symlink plan must pass");

        // 2. Symlink write rejected.
        let write_link_plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "out_link".to_string(),
                oid: dummy_oid,
                mode: 0o120000,
            }],
            stats: PlanStats::default(),
        };
        let err = validate_platform_symlink_support(&root_fd, &write_link_plan)
            .expect_err("symlink write must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::Unsupported);

        // 3. Symlink delete rejected.
        let delete_link_plan = WorktreeUpdatePlan {
            to_delete: vec!["existing_link".to_string()],
            to_write: Vec::new(),
            stats: PlanStats::default(),
        };
        let err = validate_platform_symlink_support(&root_fd, &delete_link_plan)
            .expect_err("symlink delete must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::Unsupported);

        // 4. Overwriting an existing symlink leaf with a regular file rejected.
        let overwrite_link_plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "existing_link".to_string(),
                oid: dummy_oid,
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        let err = validate_platform_symlink_support(&root_fd, &overwrite_link_plan)
            .expect_err("symlink overwrite must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::Unsupported);

        // 5. Replacing a symlink ancestor rejected.
        let anc_link_plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "anc_link/child.txt".to_string(),
                oid: dummy_oid,
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        let err = validate_platform_symlink_support(&root_fd, &anc_link_plan)
            .expect_err("symlink ancestor replacement must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::Unsupported);

        // 6. Replacing a directory containing a nested symlink rejected.
        let replaced_dir_plan = WorktreeUpdatePlan {
            to_delete: Vec::new(),
            to_write: vec![WorktreeWriteOp {
                path: "dir_with_link".to_string(),
                oid: dummy_oid,
                mode: 0o100644,
            }],
            stats: PlanStats::default(),
        };
        let err = validate_platform_symlink_support(&root_fd, &replaced_dir_plan)
            .expect_err("replacing dir containing symlink must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::Unsupported);
    }

    #[test]
    fn ephemeral_cache_outside_storage_skips_storage_and_symlink_and_fails_closed() {
        let base = tempfile::tempdir().expect("base tempdir");
        let storage = base.path().join(".libra");
        let inside_tmp = storage.join("tmp");
        let safe_tmp = base.path().join("safe-tmp");
        fs::create_dir_all(&inside_tmp).expect("mkdir .libra/tmp");
        fs::create_dir_all(&safe_tmp).expect("mkdir safe-tmp");

        assert!(
            is_path_inside_storage(&storage, &storage).expect("storage inside storage"),
            "storage itself must be considered inside storage"
        );
        assert!(
            is_path_inside_storage(&inside_tmp, &storage).expect("subdir inside storage"),
            ".libra/tmp must be considered inside storage"
        );
        assert!(
            !is_path_inside_storage(&safe_tmp, &storage).expect("safe sibling outside storage"),
            "sibling temp dir must be outside storage"
        );

        let unsafe_candidates = vec![storage.clone(), inside_tmp.clone()];
        #[cfg(unix)]
        let mut unsafe_candidates = unsafe_candidates;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sneaky_link = base.path().join("tmpdir-symlink-into-storage");
            symlink(&inside_tmp, &sneaky_link).expect("create symlink into .libra");
            assert!(
                is_path_inside_storage(&sneaky_link, &storage)
                    .expect("symlinked TMPDIR must resolve inside storage"),
                "symlink pointing inside .libra must be detected as inside storage"
            );
            unsafe_candidates.push(sneaky_link);
        }

        // When ONLY candidates inside `.libra` (or symlinks into `.libra`) are
        // provided, creation MUST fail closed with PermissionDenied and create
        // zero entries inside `.libra`.
        let err =
            create_ephemeral_cache_outside_storage_from_candidates(&storage, &unsafe_candidates)
                .expect_err("must refuse to create ephemeral cache inside .libra");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            fs::read_dir(&inside_tmp).expect("read .libra/tmp").count(),
            0,
            "zero files/dirs may be created inside .libra/tmp"
        );

        // When a safe fallback candidate follows unsafe ones, it skips every
        // unsafe candidate and creates the 0o700 cache strictly inside `safe_tmp`.
        let mut mixed_candidates = unsafe_candidates;
        mixed_candidates.push(safe_tmp.clone());
        let cache =
            create_ephemeral_cache_outside_storage_from_candidates(&storage, &mixed_candidates)
                .expect("must fall back to safe candidate outside .libra");
        assert!(
            cache
                .path()
                .starts_with(fs::canonicalize(&safe_tmp).expect("canon safe")),
            "ephemeral cache '{}' must live under safe_tmp '{}'",
            cache.path().display(),
            safe_tmp.display()
        );
        assert!(
            !is_path_inside_storage(cache.path(), &storage).expect("cache outside storage"),
            "ephemeral cache must be strictly outside .libra"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(cache.path())
                .expect("cache meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "ephemeral cache dir must be 0o700");
        }
    }
}
