//! Single source of truth for `rev-list --objects` traversal: pending object
//! queue (CLI tags/trees/blobs and `--indexed-objects`), uninteresting closures,
//! `--in-commit-order` interleaving, `--filter` predicate application, and
//! pathspec pruning (ADR-RL-07 / ADR-RL-08 / RL-09 / RL-10 / RL-11 / RL-12).

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        commit::Commit,
        tag::Tag,
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    },
};

use super::{
    rev_list_cherry::RevListSelectedCommit, rev_list_filter_spec::ObjectFilter,
    rev_list_output::RevListObject,
};
use crate::{
    command::replace,
    utils::{
        client_storage::{ClientStorage, ObjectReadFailure},
        error::{CliError, CliResult, StableErrorCode},
    },
};

/// Maximum tree nesting depth permitted during `rev-list --objects` traversal.
pub(super) const MAX_OBJECT_WALK_DEPTH: usize = 4096;

/// Maximum total tree entries visited across a single `rev-list` object walk
/// (aligned with `object_ext::MAX_TREE_ENTRIES` and `tree_plumbing::MAX_TREE_ENTRIES`).
pub(super) const MAX_OBJECT_WALK_ENTRIES: usize = 1_000_000;

/// Maximum live memory (retained walk state/outputs + active traversal stack
/// frames) and cumulative decoded tree bytes permitted across a single
/// `rev-list` object walk (256 MiB).
pub(super) const MAX_OBJECT_WALK_BYTES: usize = 256 * 1024 * 1024;

/// Maximum raw decoded size permitted when reading a single tree object
/// (32 MiB, aligned with `preview_object::MAX_OBJECT_BYTES`).
pub(super) const MAX_TREE_OBJECT_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum raw decoded size permitted when reading a single commit object
/// (4 MiB, aligned with `ClientStorage::commit_parents_many`).
pub(super) const MAX_COMMIT_OBJECT_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum raw decoded size permitted when reading a single annotated tag
/// object (1 MiB, aligned with `tag::MAX_TAG_OBJECT_BYTES`).
pub(super) const MAX_TAG_OBJECT_BYTES: u64 = 1024 * 1024;

/// Maximum raw decoded size permitted when reading a single blob object during
/// `--cherry` / `--cherry-pick` / `--cherry-mark` patch-id computation (32 MiB,
/// aligned with `preview_object::MAX_OBJECT_BYTES`).
pub(super) const MAX_CHERRY_BLOB_BYTES: u64 = 32 * 1024 * 1024;

/// Maximum annotated-tag peel chain depth permitted when resolving `rev-list`
/// endpoints or ref inventory targets.
pub(super) const MAX_TAG_PEEL_DEPTH: usize = 64;

/// Conservative per-entry memory charge for `HashSet<ObjectHash>` tables.
pub(super) const HASH_SET_ENTRY_BYTES: usize = std::mem::size_of::<ObjectHash>() + 16;

const TREE_MIN_DEPTH_ENTRY_BYTES: usize =
    std::mem::size_of::<ObjectHash>() + std::mem::size_of::<usize>() + 16;
const BLOB_SIZE_CACHE_ENTRY_BYTES: usize =
    std::mem::size_of::<ObjectHash>() + std::mem::size_of::<Option<u64>>() + 16;

/// Kind of non-commit object on the pending or uninteresting list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingObjectKind {
    Tag,
    Tree,
    Blob,
}

/// One non-commit object queued from CLI endpoints (tags, trees, blobs) or
/// `--indexed-objects` (RL-09 / RL-10 / RL-12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingObject {
    pub(super) oid: ObjectHash,
    pub(super) kind: PendingObjectKind,
    /// Object name/path (`tag.tag_name` for tags, worktree-relative path for
    /// `<rev>:<path>` or index entries, `""` for `<rev>^{tree}` / root tree).
    pub(super) name: String,
    /// True when the object was explicitly provided by the user (exempt from
    /// `--filter` unless `--filter-provided-objects` or revoked by an earlier
    /// commit/tree visit; ADR-RL-08).
    pub(super) user_provided: bool,
}

/// One negative non-commit endpoint (`^<tree>`, `^<blob>`, `^<tag>`,
/// `--not --indexed-objects`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UninterestingObject {
    pub(super) oid: ObjectHash,
    pub(super) kind: PendingObjectKind,
}

/// Ordered output event produced by [`collect_rev_list_events`] (ADR-RL-07 /
/// RL-09 / RL-11). Stores only indices into `commits` and `objects` so the
/// walk never duplicates object OIDs or paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RevListEvent {
    /// Emit the selected commit at `index` in `commits`.
    Commit(usize),
    /// Emit the enumerated non-commit object at `index` in `objects`.
    Object(usize),
}

/// A parsed annotated tag paired with its raw decoded payload size for
/// byte-weighted walk accounting.
#[derive(Debug, Clone)]
pub(super) struct LoadedTag {
    pub(super) tag: Tag,
    pub(super) raw_bytes: usize,
}

/// A parsed commit paired with its raw decoded payload size for byte-weighted
/// walk accounting.
#[derive(Debug, Clone)]
pub(super) struct LoadedCommit {
    pub(super) commit: Commit,
    pub(super) raw_bytes: usize,
}

/// A parsed tree paired with its raw decoded payload size for byte-weighted
/// walk accounting.
#[derive(Debug, Clone)]
pub(super) struct LoadedTree {
    pub(super) tree: Tree,
    pub(super) raw_bytes: usize,
}

/// Per-walk resource budget capping visited tree entries, live memory bytes
/// (retained walk state/outputs + active traversal stack frames), cumulative
/// decoded object bytes, and per-object bounded read limits.
#[derive(Debug, Clone)]
pub(super) struct ObjectWalkBudget {
    pub(super) max_entries: usize,
    pub(super) max_bytes: usize,
    pub(super) max_tree_bytes: u64,
    pub(super) max_commit_bytes: u64,
    pub(super) max_tag_bytes: u64,
    pub(super) max_blob_bytes: u64,
    visited_entries: usize,
    retained_bytes: usize,
    active_frame_bytes: usize,
    decoded_bytes: usize,
}

impl Default for ObjectWalkBudget {
    fn default() -> Self {
        Self::new(
            MAX_OBJECT_WALK_ENTRIES,
            MAX_OBJECT_WALK_BYTES,
            MAX_TREE_OBJECT_BYTES,
            MAX_COMMIT_OBJECT_BYTES,
        )
    }
}

impl ObjectWalkBudget {
    pub(super) const fn new(
        max_entries: usize,
        max_bytes: usize,
        max_tree_bytes: u64,
        max_commit_bytes: u64,
    ) -> Self {
        Self {
            max_entries,
            max_bytes,
            max_tree_bytes,
            max_commit_bytes,
            max_tag_bytes: MAX_TAG_OBJECT_BYTES,
            max_blob_bytes: MAX_CHERRY_BLOB_BYTES,
            visited_entries: 0,
            retained_bytes: 0,
            active_frame_bytes: 0,
            decoded_bytes: 0,
        }
    }

    #[cfg(test)]
    pub(super) const fn with_max_tag_bytes(mut self, max_tag_bytes: u64) -> Self {
        self.max_tag_bytes = max_tag_bytes;
        self
    }

    #[cfg(test)]
    pub(super) const fn with_max_blob_bytes(mut self, max_blob_bytes: u64) -> Self {
        self.max_blob_bytes = max_blob_bytes;
        self
    }

    fn live_bytes(&self) -> usize {
        self.retained_bytes.saturating_add(self.active_frame_bytes)
    }

    pub(super) fn remaining_live_bytes(&self) -> usize {
        self.max_bytes.saturating_sub(self.live_bytes())
    }

    pub(super) fn remaining_decoded_bytes(&self) -> usize {
        self.max_bytes.saturating_sub(self.decoded_bytes)
    }

    pub(super) fn memory_limit_error(&self, context: &str) -> CliError {
        CliError::fatal(format!(
            "{context} exceeded maximum memory budget ({} bytes)",
            self.max_bytes
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128)
    }

    pub(super) fn charge_entry(&mut self, context: &str) -> CliResult<()> {
        self.visited_entries = self.visited_entries.saturating_add(1);
        if self.visited_entries > self.max_entries {
            return Err(CliError::fatal(format!(
                "{context} exceeded maximum tree entry limit ({})",
                self.max_entries
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128));
        }
        Ok(())
    }

    pub(super) fn charge_retained(&mut self, bytes: usize, context: &str) -> CliResult<()> {
        let next_retained = self.retained_bytes.saturating_add(bytes);
        if next_retained.saturating_add(self.active_frame_bytes) > self.max_bytes {
            return Err(self.memory_limit_error(context));
        }
        self.retained_bytes = next_retained;
        Ok(())
    }

    pub(super) fn charge_frame(&mut self, bytes: usize, context: &str) -> CliResult<()> {
        let next_active = self.active_frame_bytes.saturating_add(bytes);
        if self.retained_bytes.saturating_add(next_active) > self.max_bytes {
            return Err(self.memory_limit_error(context));
        }
        self.active_frame_bytes = next_active;
        Ok(())
    }

    pub(super) fn release_frame(&mut self, bytes: usize) {
        self.active_frame_bytes = self.active_frame_bytes.saturating_sub(bytes);
    }

    pub(super) fn charge_decoded(&mut self, raw_bytes: usize, context: &str) -> CliResult<()> {
        let next_decoded = self.decoded_bytes.saturating_add(raw_bytes);
        if next_decoded > self.max_bytes {
            return Err(self.memory_limit_error(context));
        }
        self.decoded_bytes = next_decoded;
        Ok(())
    }

    fn effective_read_limit(&self, per_object_max: u64, context: &str) -> CliResult<u64> {
        let remaining = self
            .remaining_live_bytes()
            .min(self.remaining_decoded_bytes());
        if remaining == 0 {
            return Err(self.memory_limit_error(context));
        }
        let remaining_u64 = u64::try_from(remaining).unwrap_or(u64::MAX);
        Ok(per_object_max.min(remaining_u64))
    }

    pub(super) fn tree_read_limit(&self, context: &str) -> CliResult<u64> {
        self.effective_read_limit(self.max_tree_bytes, context)
    }

    pub(super) fn commit_read_limit(&self, context: &str) -> CliResult<u64> {
        self.effective_read_limit(self.max_commit_bytes, context)
    }

    pub(super) fn tag_read_limit(&self, context: &str) -> CliResult<u64> {
        self.effective_read_limit(self.max_tag_bytes, context)
    }

    pub(super) fn blob_read_limit(&self, context: &str) -> CliResult<u64> {
        self.effective_read_limit(self.max_blob_bytes, context)
    }

    pub(super) fn spec_read_limits(&self, context: &str) -> CliResult<(u64, u64, u64, usize)> {
        let remaining = self
            .remaining_live_bytes()
            .min(self.remaining_decoded_bytes());
        if remaining == 0 {
            return Err(self.memory_limit_error(context));
        }
        let remaining_u64 = u64::try_from(remaining).unwrap_or(u64::MAX);
        Ok((
            self.max_tag_bytes.min(remaining_u64),
            self.max_commit_bytes.min(remaining_u64),
            self.max_tree_bytes.min(remaining_u64),
            remaining,
        ))
    }
}

/// Conservative heap + inline memory footprint of a parsed tree's items slice.
pub(super) fn tree_items_memory_bytes(items: &[TreeItem]) -> usize {
    let base = items.len().saturating_mul(std::mem::size_of::<TreeItem>());
    let names = items
        .iter()
        .fold(0usize, |acc, item| acc.saturating_add(item.name.len()));
    base.saturating_add(names)
}

/// Conservative heap + inline memory footprint of a retained [`Commit`].
pub(super) fn commit_memory_bytes(commit: &Commit) -> usize {
    std::mem::size_of::<Commit>()
        .saturating_add(
            commit
                .parent_commit_ids // SHALLOW-DISPLAY: memory footprint accounting only
                .len()
                .saturating_mul(std::mem::size_of::<ObjectHash>()),
        )
        .saturating_add(commit.author.name.len())
        .saturating_add(commit.author.email.len())
        .saturating_add(commit.author.timezone.len())
        .saturating_add(commit.committer.name.len())
        .saturating_add(commit.committer.email.len())
        .saturating_add(commit.committer.timezone.len())
        .saturating_add(commit.message.len())
}

/// Conservative memory footprint of one retained [`PendingObject`].
pub(super) const fn pending_object_memory_bytes(name_len: usize) -> usize {
    std::mem::size_of::<PendingObject>().saturating_add(name_len)
}

/// Conservative memory footprint of one retained [`UninterestingObject`].
pub(super) const fn uninteresting_object_memory_bytes() -> usize {
    std::mem::size_of::<UninterestingObject>()
}

/// Conservative memory footprint of one `HashSet<String>` / `HashMap<String, _>` entry.
pub(super) const fn string_set_entry_bytes(len: usize) -> usize {
    std::mem::size_of::<String>()
        .saturating_add(len)
        .saturating_add(16)
}

/// Returns `true` only when `err` represents a genuinely absent object
/// (`ObjectNotFound` without a read-policy refusal). Corruption, parse
/// failures, oversized-object refusals, and I/O errors return `false`.
pub(super) fn is_missing_object_error(err: &GitError) -> bool {
    ClientStorage::classify_read_failure(err) == ObjectReadFailure::Missing
}

/// Format Git's `t6102` expected-vs-actual object type mismatch diagnostic.
pub(super) fn expected_type_mismatch_error(
    oid: &ObjectHash,
    expected: ObjectType,
    actual: ObjectType,
) -> CliError {
    CliError::failure(format!(
        "{oid} is not a {expected} (object {oid} is a {actual}, not a {expected})"
    ))
    .with_stable_code(StableErrorCode::RepoCorrupt)
    .with_exit_code(128)
}

/// Map a non-missing object read/parse failure into a fail-closed `CliError`.
pub(super) fn object_load_cli_error(
    kind: &str,
    oid: &ObjectHash,
    context: Option<&str>,
    error: GitError,
) -> CliError {
    if let GitError::InvalidObjectInfo(ref msg) = error
        && let Some(detail) = msg.strip_prefix("unexpected object type: ")
    {
        return CliError::failure(detail.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128);
    }
    let stable_code = match ClientStorage::classify_read_failure(&error) {
        ObjectReadFailure::Unavailable => StableErrorCode::IoReadFailed,
        ObjectReadFailure::Corrupt
        | ObjectReadFailure::TooLarge
        | ObjectReadFailure::Missing
        | ObjectReadFailure::Other => StableErrorCode::RepoCorrupt,
    };
    let message = match context {
        Some(ctx) if !ctx.is_empty() => {
            format!("failed to load {kind} object {oid} at '{ctx}': {error}")
        }
        _ => format!("failed to load {kind} object {oid}: {error}"),
    };
    CliError::fatal(message)
        .with_stable_code(stable_code)
        .with_exit_code(128)
}

/// Read-only object source used by the object walker and revision selection.
/// Implemented for [`ClientStorage`] in production and for in-memory fixtures
/// in unit tests.
pub(super) trait ObjectWalkSource {
    fn probe_object_type_local(
        &self,
        oid: &ObjectHash,
        max_tag_bytes: u64,
    ) -> Result<ObjectType, GitError>;
    fn load_tag_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTag, GitError>;
    fn load_commit_local(&self, oid: &ObjectHash, max_bytes: u64)
    -> Result<LoadedCommit, GitError>;
    fn load_tree_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTree, GitError>;
    fn load_blob_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError>;
    fn load_raw_commit_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError>;
    fn decoded_blob_size_local(&self, oid: &ObjectHash) -> Result<Option<u64>, GitError>;
}

/// Probe an object's type without materializing blob/tree payloads, while
/// enforcing `max_tag_bytes` on annotated tag objects.
pub(super) fn probe_local_object_type_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_tag_bytes: u64,
) -> Result<ObjectType, GitError> {
    let resolved = replace::resolve(*hash);
    storage.get_object_type_streaming(&resolved, max_tag_bytes)
}

/// Load a typed object directly from storage (honouring `refs/replace/*`) with
/// a strict pre-allocation byte limit and hash/type verification, never
/// triggering on-demand promisor lazy fetches.
fn load_local_typed_object_bounded<T: ObjectTrait>(
    storage: &ClientStorage,
    hash: &ObjectHash,
    expected_type: ObjectType,
    max_bytes: u64,
) -> Result<(T, usize), GitError> {
    let resolved = replace::resolve(*hash);
    let (data, actual_type) = match storage.get_typed_with_limit(&resolved, max_bytes) {
        Ok(result) => result,
        Err(err) if ClientStorage::classify_read_failure(&err) == ObjectReadFailure::TooLarge => {
            if let Ok(actual_type) = probe_local_object_type_bounded(storage, hash, max_bytes)
                && actual_type != expected_type
            {
                return Err(GitError::InvalidObjectInfo(format!(
                    "unexpected object type: {hash} is not a {expected_type} (object {hash} is a {actual_type}, not a {expected_type})"
                )));
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    if actual_type != expected_type {
        return Err(GitError::InvalidObjectInfo(format!(
            "unexpected object type: {hash} is not a {expected_type} (object {hash} is a {actual_type}, not a {expected_type})"
        )));
    }
    let raw_bytes = data.len();
    let parsed = T::from_bytes(&data, resolved)?;
    Ok((parsed, raw_bytes))
}

/// Load a tag object directly from storage with a strict byte bound.
pub(super) fn load_local_tag_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_bytes: u64,
) -> Result<LoadedTag, GitError> {
    load_local_typed_object_bounded::<Tag>(storage, hash, ObjectType::Tag, max_bytes)
        .map(|(tag, raw_bytes)| LoadedTag { tag, raw_bytes })
}

/// Load a commit object directly from storage with a strict byte bound.
pub(super) fn load_local_commit_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_bytes: u64,
) -> Result<LoadedCommit, GitError> {
    load_local_typed_object_bounded::<Commit>(storage, hash, ObjectType::Commit, max_bytes)
        .map(|(commit, raw_bytes)| LoadedCommit { commit, raw_bytes })
}

/// Load a tree object directly from storage with a strict byte bound.
pub(super) fn load_local_tree_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_bytes: u64,
) -> Result<LoadedTree, GitError> {
    load_local_typed_object_bounded::<Tree>(storage, hash, ObjectType::Tree, max_bytes)
        .map(|(tree, raw_bytes)| LoadedTree { tree, raw_bytes })
}

/// Load raw blob bytes directly from storage with a strict byte bound and
/// type/hash verification.
pub(super) fn load_local_blob_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_bytes: u64,
) -> Result<Vec<u8>, GitError> {
    let resolved = replace::resolve(*hash);
    let (data, actual_type) = storage.get_typed_with_limit(&resolved, max_bytes)?;
    if actual_type != ObjectType::Blob {
        return Err(GitError::InvalidObjectInfo(format!(
            "unexpected object type: {hash} is not a blob (object {hash} is a {actual_type}, not a blob)"
        )));
    }
    Ok(data)
}

/// Load raw commit bytes directly from storage with a strict byte bound and
/// type/hash verification (for `--header` streaming).
pub(super) fn load_local_raw_commit_bounded(
    storage: &ClientStorage,
    hash: &ObjectHash,
    max_bytes: u64,
) -> Result<Vec<u8>, GitError> {
    let resolved = replace::resolve(*hash);
    let (data, actual_type) = storage.get_typed_with_limit(&resolved, max_bytes)?;
    if actual_type != ObjectType::Commit {
        return Err(GitError::InvalidObjectInfo(format!(
            "unexpected object type: {hash} is not a commit (object {hash} is a {actual_type}, not a commit)"
        )));
    }
    Ok(data)
}

impl ObjectWalkSource for ClientStorage {
    fn probe_object_type_local(
        &self,
        oid: &ObjectHash,
        max_tag_bytes: u64,
    ) -> Result<ObjectType, GitError> {
        probe_local_object_type_bounded(self, oid, max_tag_bytes)
    }

    fn load_tag_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTag, GitError> {
        load_local_tag_bounded(self, oid, max_bytes)
    }

    fn load_commit_local(
        &self,
        oid: &ObjectHash,
        max_bytes: u64,
    ) -> Result<LoadedCommit, GitError> {
        load_local_commit_bounded(self, oid, max_bytes)
    }

    fn load_tree_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<LoadedTree, GitError> {
        load_local_tree_bounded(self, oid, max_bytes)
    }

    fn load_blob_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError> {
        load_local_blob_bounded(self, oid, max_bytes)
    }

    fn load_raw_commit_local(&self, oid: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, GitError> {
        load_local_raw_commit_bounded(self, oid, max_bytes)
    }

    fn decoded_blob_size_local(&self, oid: &ObjectHash) -> Result<Option<u64>, GitError> {
        let resolved = replace::resolve(*oid);
        self.decoded_object_size(&resolved)
    }
}

pub(super) type TreeLeafEntry = (PathBuf, TreeItemMode, ObjectHash);

/// Iteratively expand all leaf entries `(PathBuf, TreeItemMode, ObjectHash)`
/// under `root_tree_id` using bounded tree reads, cycle/depth/entry caps, and
/// active-frame memory accounting on `budget`.
///
/// When `include_gitlinks` is `true`, `TreeItemMode::Commit` submodule entries
/// are kept as leaf entries without loading the referenced submodule commit;
/// when `false`, gitlinks are skipped (matching `TreeExt::get_plain_items()`).
///
/// Returns `(entries, output_frame_bytes)` where `output_frame_bytes` is the
/// transient active-frame charge held on `budget` for the returned `Vec`; the
/// caller should call `budget.release_frame(output_frame_bytes)` once `entries`
/// is dropped.
pub(super) fn collect_tree_entries_bounded<S: ObjectWalkSource>(
    source: &S,
    root_tree_id: &ObjectHash,
    include_gitlinks: bool,
    budget: &mut ObjectWalkBudget,
    context: &str,
) -> CliResult<(Vec<TreeLeafEntry>, usize)> {
    struct TreeBlobFrame {
        tree_id: ObjectHash,
        prefix: PathBuf,
        items: Vec<TreeItem>,
        next_idx: usize,
        charged_bytes: usize,
    }

    let mut stack: Vec<TreeBlobFrame> = Vec::new();
    let mut output_frame_bytes = 0usize;
    let release_all = |budget: &mut ObjectWalkBudget, stack: &[TreeBlobFrame], out_bytes: usize| {
        for frame in stack {
            budget.release_frame(frame.charged_bytes);
        }
        budget.release_frame(out_bytes);
    };

    let root_limit = budget.tree_read_limit(context)?;
    let loaded_root = source
        .load_tree_local(root_tree_id, root_limit)
        .map_err(|error| object_load_cli_error("tree", root_tree_id, None, error))?;
    budget.charge_decoded(loaded_root.raw_bytes, context)?;

    let root_frame_bytes = std::mem::size_of::<TreeBlobFrame>()
        .saturating_add(tree_items_memory_bytes(&loaded_root.tree.tree_items))
        .saturating_add(HASH_SET_ENTRY_BYTES);
    budget.charge_frame(root_frame_bytes, context)?;

    let mut active_ancestors: HashSet<ObjectHash> = HashSet::new();
    active_ancestors.insert(*root_tree_id);
    stack.push(TreeBlobFrame {
        tree_id: *root_tree_id,
        prefix: PathBuf::new(),
        items: loaded_root.tree.tree_items,
        next_idx: 0,
        charged_bytes: root_frame_bytes,
    });

    let mut entries: Vec<(PathBuf, TreeItemMode, ObjectHash)> = Vec::new();

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx >= frame.items.len() {
            if let Some(finished) = stack.pop() {
                budget.release_frame(finished.charged_bytes);
                active_ancestors.remove(&finished.tree_id);
            }
            continue;
        }
        if let Err(err) = budget.charge_entry(context) {
            release_all(budget, &stack, output_frame_bytes);
            return Err(err);
        }
        let (item_id, item_mode, child_path) = {
            let item = &frame.items[frame.next_idx];
            frame.next_idx += 1;
            let child_path = if frame.prefix.as_os_str().is_empty() {
                PathBuf::from(&item.name)
            } else {
                frame.prefix.join(&item.name)
            };
            (item.id, item.mode, child_path)
        };

        match item_mode {
            TreeItemMode::Tree => {
                if active_ancestors.contains(&item_id) {
                    release_all(budget, &stack, output_frame_bytes);
                    return Err(CliError::fatal(format!(
                        "cycle detected in tree object {item_id}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
                if stack.len() > MAX_OBJECT_WALK_DEPTH {
                    release_all(budget, &stack, output_frame_bytes);
                    return Err(CliError::fatal(format!(
                        "tree nesting depth exceeds maximum allowed depth ({MAX_OBJECT_WALK_DEPTH})"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
                let sub_limit = match budget.tree_read_limit(context) {
                    Ok(limit) => limit,
                    Err(err) => {
                        release_all(budget, &stack, output_frame_bytes);
                        return Err(err);
                    }
                };
                let loaded_sub = match source.load_tree_local(&item_id, sub_limit) {
                    Ok(loaded) => loaded,
                    Err(error) => {
                        release_all(budget, &stack, output_frame_bytes);
                        return Err(object_load_cli_error("tree", &item_id, None, error));
                    }
                };
                if let Err(err) = budget.charge_decoded(loaded_sub.raw_bytes, context) {
                    release_all(budget, &stack, output_frame_bytes);
                    return Err(err);
                }
                let frame_bytes = std::mem::size_of::<TreeBlobFrame>()
                    .saturating_add(child_path.as_os_str().len())
                    .saturating_add(tree_items_memory_bytes(&loaded_sub.tree.tree_items))
                    .saturating_add(HASH_SET_ENTRY_BYTES);
                if let Err(err) = budget.charge_frame(frame_bytes, context) {
                    release_all(budget, &stack, output_frame_bytes);
                    return Err(err);
                }
                active_ancestors.insert(item_id);
                stack.push(TreeBlobFrame {
                    tree_id: item_id,
                    prefix: child_path,
                    items: loaded_sub.tree.tree_items,
                    next_idx: 0,
                    charged_bytes: frame_bytes,
                });
            }
            TreeItemMode::Commit if !include_gitlinks => {
                // Submodule gitlinks reference commits that need not exist locally;
                // skip them when expanding blobs for diff/patch-id computation.
            }
            _ => {
                let entry_bytes = std::mem::size_of::<(PathBuf, TreeItemMode, ObjectHash)>()
                    .saturating_add(child_path.as_os_str().len())
                    .saturating_add(16);
                if let Err(err) = budget.charge_frame(entry_bytes, context) {
                    release_all(budget, &stack, output_frame_bytes);
                    return Err(err);
                }
                output_frame_bytes = output_frame_bytes.saturating_add(entry_bytes);
                entries.push((child_path, item_mode, item_id));
            }
        }
    }

    Ok((entries, output_frame_bytes))
}

/// Iteratively expand all non-submodule blob entries `(PathBuf, ObjectHash)`
/// under `root_tree_id` under `budget` (for `--cherry*` patch-id diffs).
pub(super) fn collect_tree_blobs_bounded<S: ObjectWalkSource>(
    source: &S,
    root_tree_id: &ObjectHash,
    budget: &mut ObjectWalkBudget,
    context: &str,
) -> CliResult<(Vec<(PathBuf, ObjectHash)>, usize)> {
    let (entries, frame_bytes) =
        collect_tree_entries_bounded(source, root_tree_id, false, budget, context)?;
    let blobs = entries
        .into_iter()
        .map(|(path, _mode, oid)| (path, oid))
        .collect();
    Ok((blobs, frame_bytes))
}

/// Options controlling one `rev-list --objects` traversal.
pub(super) struct ObjectWalkOptions<'a> {
    pub(super) excluded_commits: &'a HashSet<String>,
    pub(super) pending_objects: &'a [PendingObject],
    pub(super) uninteresting_objects: &'a [UninterestingObject],
    pub(super) provided_commits: &'a HashSet<ObjectHash>,
    pub(super) pathspecs: &'a [String],
    pub(super) in_commit_order: bool,
    pub(super) filter: &'a ObjectFilter,
    pub(super) filter_provided_objects: bool,
    pub(super) filter_print_omitted: bool,
}

/// Result of one object traversal: the ordered event stream (for human output),
/// the flat list of emitted non-commit objects (for JSON output & `--missing`),
/// the expected object type parallel to `objects` (for `--missing=print-info`),
/// the omitted OIDs (for `--filter-print-omitted`), and the indices of commits
/// that survived `--filter` (e.g. `object:type=`).
pub(super) struct ObjectWalkOutcome {
    pub(super) events: Vec<RevListEvent>,
    pub(super) objects: Vec<RevListObject>,
    pub(super) object_types: Vec<Option<ObjectType>>,
    pub(super) omitted_objects: Vec<String>,
    pub(super) kept_commit_indices: Vec<usize>,
}

const OBJECT_WALK_CONTEXT: &str = "rev-list --objects";

struct ObjectWalkState<'a> {
    emitted: HashSet<ObjectHash>,
    fully_walked: HashSet<ObjectHash>,
    uninteresting: HashSet<ObjectHash>,
    not_user_given: HashSet<ObjectHash>,
    user_provided_pending: HashSet<ObjectHash>,
    tree_min_depth: HashMap<ObjectHash, usize>,
    blob_size_cache: HashMap<ObjectHash, Option<u64>>,
    record_omitted: bool,
    omitted_set: HashSet<ObjectHash>,
    omitted: Vec<ObjectHash>,
    budget: &'a mut ObjectWalkBudget,
    events: Vec<RevListEvent>,
    objects: Vec<RevListObject>,
    object_types: Vec<Option<ObjectType>>,
}

impl<'a> ObjectWalkState<'a> {
    fn new(
        budget: &'a mut ObjectWalkBudget,
        pending_objects: &[PendingObject],
        uninteresting_objects: &[UninterestingObject],
        record_omitted: bool,
    ) -> CliResult<Self> {
        let mut user_provided_pending = HashSet::new();
        for pending in pending_objects {
            budget.charge_retained(
                pending_object_memory_bytes(pending.name.len()),
                OBJECT_WALK_CONTEXT,
            )?;
            if pending.user_provided && user_provided_pending.insert(pending.oid) {
                budget.charge_retained(HASH_SET_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
            }
        }
        for _item in uninteresting_objects {
            budget.charge_retained(uninteresting_object_memory_bytes(), OBJECT_WALK_CONTEXT)?;
        }
        Ok(Self {
            emitted: HashSet::new(),
            fully_walked: HashSet::new(),
            uninteresting: HashSet::new(),
            not_user_given: HashSet::new(),
            user_provided_pending,
            tree_min_depth: HashMap::new(),
            blob_size_cache: HashMap::new(),
            record_omitted,
            omitted_set: HashSet::new(),
            omitted: Vec::new(),
            budget,
            events: Vec::new(),
            objects: Vec::new(),
            object_types: Vec::new(),
        })
    }

    fn insert_emitted(&mut self, oid: ObjectHash) -> CliResult<bool> {
        if self.emitted.contains(&oid) {
            return Ok(false);
        }
        self.budget
            .charge_retained(HASH_SET_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
        Ok(self.emitted.insert(oid))
    }

    fn insert_fully_walked(&mut self, oid: ObjectHash) -> CliResult<()> {
        if !self.fully_walked.contains(&oid) {
            self.budget
                .charge_retained(HASH_SET_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
            self.fully_walked.insert(oid);
        }
        Ok(())
    }

    fn insert_uninteresting(&mut self, oid: ObjectHash) -> CliResult<()> {
        if !self.uninteresting.contains(&oid) {
            self.budget
                .charge_retained(HASH_SET_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
            self.uninteresting.insert(oid);
        }
        Ok(())
    }

    fn mark_not_user_given(&mut self, oid: ObjectHash) -> CliResult<()> {
        if self.user_provided_pending.contains(&oid) && !self.not_user_given.contains(&oid) {
            self.budget
                .charge_retained(HASH_SET_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
            self.not_user_given.insert(oid);
        }
        Ok(())
    }

    fn insert_tree_min_depth(&mut self, oid: ObjectHash, depth: usize) -> CliResult<()> {
        if !self.tree_min_depth.contains_key(&oid) {
            self.budget
                .charge_retained(TREE_MIN_DEPTH_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
        }
        self.tree_min_depth.insert(oid, depth);
        Ok(())
    }

    fn insert_blob_size(&mut self, oid: ObjectHash, size: Option<u64>) -> CliResult<()> {
        if !self.blob_size_cache.contains_key(&oid) {
            self.budget
                .charge_retained(BLOB_SIZE_CACHE_ENTRY_BYTES, OBJECT_WALK_CONTEXT)?;
        }
        self.blob_size_cache.insert(oid, size);
        Ok(())
    }

    fn push_commit_event(&mut self, idx: usize) -> CliResult<()> {
        let retained =
            std::mem::size_of::<RevListEvent>().saturating_add(std::mem::size_of::<usize>());
        self.budget.charge_retained(retained, OBJECT_WALK_CONTEXT)?;
        self.events.push(RevListEvent::Commit(idx));
        Ok(())
    }

    fn record_omitted_oid(&mut self, oid: ObjectHash) -> CliResult<()> {
        if self.record_omitted
            && !self.uninteresting.contains(&oid)
            && !self.emitted.contains(&oid)
            && self.omitted_set.insert(oid)
        {
            self.budget.charge_retained(
                HASH_SET_ENTRY_BYTES.saturating_add(std::mem::size_of::<ObjectHash>()),
                OBJECT_WALK_CONTEXT,
            )?;
            self.omitted.push(oid);
        }
        Ok(())
    }

    fn push_object(
        &mut self,
        oid: ObjectHash,
        path: String,
        expected_type: ObjectType,
    ) -> CliResult<()> {
        let oid_str = oid.to_string();
        let retained = std::mem::size_of::<RevListObject>()
            .saturating_add(oid_str.len())
            .saturating_add(path.len())
            .saturating_add(std::mem::size_of::<Option<ObjectType>>())
            .saturating_add(std::mem::size_of::<RevListEvent>());
        self.budget.charge_retained(retained, OBJECT_WALK_CONTEXT)?;
        let idx = self.objects.len();
        self.objects.push(RevListObject { oid: oid_str, path });
        self.object_types.push(Some(expected_type));
        self.events.push(RevListEvent::Object(idx));
        Ok(())
    }

    fn charge_entry(&mut self) -> CliResult<()> {
        self.budget.charge_entry(OBJECT_WALK_CONTEXT)
    }
}

/// Run the unified `--objects` traversal over `commits` and pending objects,
/// producing the ordered [`RevListEvent`] stream (ADR-RL-07 / ADR-RL-08).
#[cfg(test)]
pub(super) fn collect_rev_list_events<S: ObjectWalkSource>(
    source: &S,
    commits: &[RevListSelectedCommit],
    opts: &ObjectWalkOptions<'_>,
) -> CliResult<ObjectWalkOutcome> {
    let mut budget = ObjectWalkBudget::default();
    collect_rev_list_events_with_budget(source, commits, opts, &mut budget)
}

/// Run the unified `--objects` traversal with an explicit [`ObjectWalkBudget`].
pub(super) fn collect_rev_list_events_with_budget<S: ObjectWalkSource>(
    source: &S,
    commits: &[RevListSelectedCommit],
    opts: &ObjectWalkOptions<'_>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<ObjectWalkOutcome> {
    let mut walk = ObjectWalkState::new(
        budget,
        opts.pending_objects,
        opts.uninteresting_objects,
        opts.filter_print_omitted && opts.filter.is_active(),
    )?;

    // 1. Seed uninteresting closure from explicitly excluded commits (`^spec`,
    //    range starts, symmetric merge bases) and negative non-commit endpoints
    //    (`^<tree>`, `^<blob>`, `^<tag>`, `--not --indexed-objects`).
    for id in opts.excluded_commits {
        let commit_id = crate::internal::object_format::parse_repo_oid(id).map_err(|error| {
            CliError::fatal(format!("bad excluded commit object id '{id}': {error}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128)
        })?;
        let commit_limit = walk.budget.commit_read_limit(OBJECT_WALK_CONTEXT)?;
        match source.load_commit_local(&commit_id, commit_limit) {
            Ok(loaded_commit) => {
                walk.budget
                    .charge_decoded(loaded_commit.raw_bytes, OBJECT_WALK_CONTEXT)?;
                seed_uninteresting_tree_iter(source, loaded_commit.commit.tree_id, &mut walk)?;
            }
            Err(err) if is_missing_object_error(&err) => {}
            Err(err) => {
                return Err(object_load_cli_error("commit", &commit_id, None, err));
            }
        }
    }
    for item in opts.uninteresting_objects {
        match item.kind {
            PendingObjectKind::Tag | PendingObjectKind::Blob => {
                walk.insert_uninteresting(item.oid)?;
                walk.insert_emitted(item.oid)?;
            }
            PendingObjectKind::Tree => {
                seed_uninteresting_tree_iter(source, item.oid, &mut walk)?;
            }
        }
    }

    let fully_included = opts.pathspecs.is_empty();
    let mut kept_commit_indices = Vec::new();

    if opts.in_commit_order {
        // RL-11 (`--in-commit-order`): emit each commit, drain CLI/index
        // pending objects right after the first commit, then walk that
        // commit's root tree immediately.
        let mut pending_drained = false;
        for (idx, selected) in commits.iter().enumerate() {
            // ADR-RL-08: processing a commit marks its root tree NOT_USER_GIVEN.
            walk.mark_not_user_given(selected.commit.tree_id)?;

            let commit_exempt = !opts.filter_provided_objects
                && opts.provided_commits.contains(&selected.commit.id);
            if commit_exempt || opts.filter.allows_commit() {
                walk.push_commit_event(idx)?;
                kept_commit_indices.push(idx);
            } else {
                walk.record_omitted_oid(selected.commit.id)?;
            }

            if !pending_drained {
                drain_pending_objects(source, opts, fully_included, &mut walk)?;
                pending_drained = true;
            }

            collect_tree_objects_iter(
                source,
                selected.commit.tree_id,
                String::new(),
                fully_included,
                false,
                opts,
                &mut walk,
            )?;
        }
        if !pending_drained {
            drain_pending_objects(source, opts, fully_included, &mut walk)?;
        }
    } else {
        // Default Git `traverse_commit_list` order (RL-09):
        //   all commits -> CLI/index pending non-commit objects -> commit trees.
        for (idx, selected) in commits.iter().enumerate() {
            // ADR-RL-08: processing a commit marks its root tree NOT_USER_GIVEN
            // before pending objects are drained (so `--filter=tree:0 HEAD HEAD^{tree}`
            // revokes exemption on `HEAD^{tree}`).
            walk.mark_not_user_given(selected.commit.tree_id)?;

            let commit_exempt = !opts.filter_provided_objects
                && opts.provided_commits.contains(&selected.commit.id);
            if commit_exempt || opts.filter.allows_commit() {
                walk.push_commit_event(idx)?;
                kept_commit_indices.push(idx);
            } else {
                walk.record_omitted_oid(selected.commit.id)?;
            }
        }

        drain_pending_objects(source, opts, fully_included, &mut walk)?;

        for selected in commits {
            collect_tree_objects_iter(
                source,
                selected.commit.tree_id,
                String::new(),
                fully_included,
                false,
                opts,
                &mut walk,
            )?;
        }
    }

    let kept_commit_ids: HashSet<ObjectHash> = kept_commit_indices
        .iter()
        .map(|&idx| commits[idx].commit.id)
        .collect();
    let omitted_objects = walk
        .omitted
        .into_iter()
        .filter(|oid| !walk.emitted.contains(oid) && !kept_commit_ids.contains(oid))
        .map(|oid| oid.to_string())
        .collect();

    Ok(ObjectWalkOutcome {
        events: walk.events,
        objects: walk.objects,
        object_types: walk.object_types,
        omitted_objects,
        kept_commit_indices,
    })
}

fn drain_pending_objects<S: ObjectWalkSource>(
    source: &S,
    opts: &ObjectWalkOptions<'_>,
    fully_included: bool,
    walk: &mut ObjectWalkState<'_>,
) -> CliResult<()> {
    for pending in opts.pending_objects {
        if walk.uninteresting.contains(&pending.oid) {
            continue;
        }
        let is_exempt = pending.user_provided
            && !opts.filter_provided_objects
            && !walk.not_user_given.contains(&pending.oid);

        match pending.kind {
            PendingObjectKind::Tag => {
                if is_exempt || opts.filter.allows_tag() {
                    if walk.insert_emitted(pending.oid)? {
                        walk.push_object(pending.oid, pending.name.clone(), ObjectType::Tag)?;
                    }
                } else {
                    walk.record_omitted_oid(pending.oid)?;
                }
            }
            PendingObjectKind::Blob => {
                if !(fully_included || pathspec_matches(&pending.name, opts.pathspecs)) {
                    continue;
                }
                if walk.emitted.contains(&pending.oid) {
                    continue;
                }
                let keep = if is_exempt {
                    true
                } else {
                    allows_blob_with_source(
                        source,
                        opts.filter,
                        &pending.oid,
                        &pending.name,
                        0,
                        walk,
                    )?
                };
                if keep {
                    if walk.insert_emitted(pending.oid)? {
                        walk.push_object(pending.oid, pending.name.clone(), ObjectType::Blob)?;
                    }
                } else {
                    walk.record_omitted_oid(pending.oid)?;
                }
            }
            PendingObjectKind::Tree => {
                let tree_full = fully_included
                    || (!pending.name.is_empty()
                        && pathspec_matches(&pending.name, opts.pathspecs));
                if !(fully_included
                    || pending.name.is_empty()
                    || pathspec_descend_tree(&pending.name, opts.pathspecs))
                {
                    continue;
                }
                collect_tree_objects_iter(
                    source,
                    pending.oid,
                    pending.name.clone(),
                    tree_full,
                    pending.user_provided,
                    opts,
                    walk,
                )?;
            }
        }
    }
    Ok(())
}

/// Iteratively mark an excluded/uninteresting tree and its full closure as
/// covered WITHOUT emitting anything. Missing trees (`ObjectNotFound`) on the
/// excluded side stop descent cleanly (shallow/promisor boundaries), while
/// corrupt/unreadable/oversized trees fail closed and depth, entry, byte, and
/// ancestor-cycle bounds are enforced.
fn seed_uninteresting_tree_iter<S: ObjectWalkSource>(
    source: &S,
    root_tree_id: ObjectHash,
    walk: &mut ObjectWalkState<'_>,
) -> CliResult<()> {
    struct SeedFrame {
        tree_id: ObjectHash,
        items: Vec<TreeItem>,
        next_idx: usize,
        charged_bytes: usize,
    }

    if walk.fully_walked.contains(&root_tree_id) {
        walk.insert_uninteresting(root_tree_id)?;
        return Ok(());
    }
    // Load BEFORE marking covered: a missing tree must NOT be recorded as
    // uninteresting, and a corrupt/unreadable tree must fail closed immediately.
    let root_limit = walk.budget.tree_read_limit(OBJECT_WALK_CONTEXT)?;
    let loaded_root = match source.load_tree_local(&root_tree_id, root_limit) {
        Ok(loaded) => loaded,
        Err(err) if is_missing_object_error(&err) => return Ok(()),
        Err(err) => {
            return Err(object_load_cli_error("tree", &root_tree_id, None, err));
        }
    };
    walk.budget
        .charge_decoded(loaded_root.raw_bytes, OBJECT_WALK_CONTEXT)?;
    let root_frame_bytes = std::mem::size_of::<SeedFrame>()
        .saturating_add(tree_items_memory_bytes(&loaded_root.tree.tree_items))
        .saturating_add(HASH_SET_ENTRY_BYTES);
    walk.budget
        .charge_frame(root_frame_bytes, OBJECT_WALK_CONTEXT)?;

    walk.insert_uninteresting(root_tree_id)?;
    walk.insert_emitted(root_tree_id)?;

    let mut active_ancestors: HashSet<ObjectHash> = HashSet::new();
    active_ancestors.insert(root_tree_id);
    let mut stack = vec![SeedFrame {
        tree_id: root_tree_id,
        items: loaded_root.tree.tree_items,
        next_idx: 0,
        charged_bytes: root_frame_bytes,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx >= frame.items.len() {
            if let Some(finished) = stack.pop() {
                walk.budget.release_frame(finished.charged_bytes);
                active_ancestors.remove(&finished.tree_id);
                walk.insert_fully_walked(finished.tree_id)?;
            }
            continue;
        }
        walk.charge_entry()?;
        let (item_id, item_mode) = {
            let item = &frame.items[frame.next_idx];
            frame.next_idx += 1;
            (item.id, item.mode)
        };

        match item_mode {
            TreeItemMode::Tree => {
                if active_ancestors.contains(&item_id) {
                    return Err(CliError::fatal(format!(
                        "cycle detected in tree object {item_id}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
                if walk.fully_walked.contains(&item_id) {
                    walk.insert_uninteresting(item_id)?;
                    continue;
                }
                if stack.len() > MAX_OBJECT_WALK_DEPTH {
                    return Err(CliError::fatal(format!(
                        "tree nesting depth exceeds maximum allowed depth ({MAX_OBJECT_WALK_DEPTH})"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
                let sub_limit = walk.budget.tree_read_limit(OBJECT_WALK_CONTEXT)?;
                let loaded_sub = match source.load_tree_local(&item_id, sub_limit) {
                    Ok(loaded) => loaded,
                    Err(err) if is_missing_object_error(&err) => continue,
                    Err(err) => {
                        return Err(object_load_cli_error("tree", &item_id, None, err));
                    }
                };
                walk.budget
                    .charge_decoded(loaded_sub.raw_bytes, OBJECT_WALK_CONTEXT)?;
                let frame_bytes = std::mem::size_of::<SeedFrame>()
                    .saturating_add(tree_items_memory_bytes(&loaded_sub.tree.tree_items))
                    .saturating_add(HASH_SET_ENTRY_BYTES);
                walk.budget.charge_frame(frame_bytes, OBJECT_WALK_CONTEXT)?;
                walk.insert_uninteresting(item_id)?;
                walk.insert_emitted(item_id)?;
                active_ancestors.insert(item_id);
                stack.push(SeedFrame {
                    tree_id: item_id,
                    items: loaded_sub.tree.tree_items,
                    next_idx: 0,
                    charged_bytes: frame_bytes,
                });
            }
            TreeItemMode::Commit => {} // gitlink — not stored in this object DB
            _ => {
                walk.insert_uninteresting(item_id)?;
                walk.insert_emitted(item_id)?;
            }
        }
    }

    Ok(())
}

/// Iteratively walk a tree in pre-order (tree itself, then entries in tree
/// order descending immediately into each subtree) with explicit depth, entry,
/// byte, and active-ancestor cycle bounds, honoring pathspecs and `--filter`.
fn collect_tree_objects_iter<S: ObjectWalkSource>(
    source: &S,
    root_tree_id: ObjectHash,
    root_prefix: String,
    fully_included: bool,
    user_provided: bool,
    opts: &ObjectWalkOptions<'_>,
    walk: &mut ObjectWalkState<'_>,
) -> CliResult<()> {
    struct WalkFrame {
        tree_id: ObjectHash,
        prefix: String,
        items: Vec<TreeItem>,
        next_idx: usize,
        fully_included: bool,
        child_depth: usize,
        charged_bytes: usize,
    }

    if walk.uninteresting.contains(&root_tree_id) {
        return Ok(());
    }

    let tree_depth_mode = opts.filter.min_tree_depth_limit().is_some();
    let is_exempt = user_provided
        && !opts.filter_provided_objects
        && !walk.not_user_given.contains(&root_tree_id);

    let (should_descend, initial_child_depth) = if !tree_depth_mode {
        if walk.fully_walked.contains(&root_tree_id) {
            return Ok(());
        }
        if is_exempt || opts.filter.allows_tree_at_depth(0) {
            if walk.insert_emitted(root_tree_id)? {
                walk.push_object(root_tree_id, root_prefix.clone(), ObjectType::Tree)?;
            }
        } else {
            walk.record_omitted_oid(root_tree_id)?;
        }
        (true, 1usize)
    } else if is_exempt {
        // User-provided exempt tree: emitted regardless of `tree:<depth>`, and
        // does not increment depth so its direct children start at depth 0
        // (Git `list-objects-filter.c:218-241` / ADR-RL-08).
        walk.insert_tree_min_depth(root_tree_id, 0)?;
        if walk.insert_emitted(root_tree_id)? {
            walk.push_object(root_tree_id, root_prefix.clone(), ObjectType::Tree)?;
        }
        (opts.filter.should_descend_to_child_depth(0), 0usize)
    } else {
        let emit_root = opts.filter.allows_tree_at_depth(0);
        let descend_root = opts.filter.should_descend_to_child_depth(1);
        if !emit_root && !descend_root {
            walk.record_omitted_oid(root_tree_id)?;
            return Ok(());
        }
        if walk
            .tree_min_depth
            .get(&root_tree_id)
            .is_some_and(|&prev| prev == 0)
        {
            return Ok(());
        }
        walk.insert_tree_min_depth(root_tree_id, 0)?;
        if emit_root {
            walk.insert_emitted(root_tree_id)?;
            walk.push_object(root_tree_id, root_prefix.clone(), ObjectType::Tree)?;
        } else {
            walk.record_omitted_oid(root_tree_id)?;
        }
        (descend_root, 1usize)
    };

    if !should_descend {
        return Ok(());
    }

    // Genuinely missing tree (`ObjectNotFound`) stops descent cleanly; the OID
    // was already emitted above so the downstream `--missing=<action>` probe
    // decides error/skip/`?<oid>`. Corrupt, unreadable, or oversized trees fail
    // closed immediately so descendants are never silently omitted.
    let root_limit = walk.budget.tree_read_limit(OBJECT_WALK_CONTEXT)?;
    let loaded_root = match source.load_tree_local(&root_tree_id, root_limit) {
        Ok(loaded) => loaded,
        Err(err) if is_missing_object_error(&err) => return Ok(()),
        Err(err) => {
            return Err(object_load_cli_error(
                "tree",
                &root_tree_id,
                (!root_prefix.is_empty()).then_some(root_prefix.as_str()),
                err,
            ));
        }
    };
    walk.budget
        .charge_decoded(loaded_root.raw_bytes, OBJECT_WALK_CONTEXT)?;
    let root_frame_bytes = std::mem::size_of::<WalkFrame>()
        .saturating_add(root_prefix.len())
        .saturating_add(tree_items_memory_bytes(&loaded_root.tree.tree_items))
        .saturating_add(HASH_SET_ENTRY_BYTES);
    walk.budget
        .charge_frame(root_frame_bytes, OBJECT_WALK_CONTEXT)?;

    let mut active_ancestors: HashSet<ObjectHash> = HashSet::new();
    active_ancestors.insert(root_tree_id);
    let mut stack = vec![WalkFrame {
        tree_id: root_tree_id,
        prefix: root_prefix,
        items: loaded_root.tree.tree_items,
        next_idx: 0,
        fully_included,
        child_depth: initial_child_depth,
        charged_bytes: root_frame_bytes,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx >= frame.items.len() {
            if let Some(finished) = stack.pop() {
                walk.budget.release_frame(finished.charged_bytes);
                active_ancestors.remove(&finished.tree_id);
                if finished.fully_included && !tree_depth_mode {
                    walk.insert_fully_walked(finished.tree_id)?;
                }
            }
            continue;
        }

        walk.charge_entry()?;
        let (item_id, item_mode, child_path, parent_fully_included, depth) = {
            let item = &frame.items[frame.next_idx];
            let child_path = if frame.prefix.is_empty() {
                item.name.clone()
            } else {
                format!("{}/{}", frame.prefix, item.name)
            };
            let info = (
                item.id,
                item.mode,
                child_path,
                frame.fully_included,
                frame.child_depth,
            );
            frame.next_idx += 1;
            info
        };

        // ADR-RL-08: inspecting a tree entry marks that entry NOT_USER_GIVEN
        // for any subsequent pending visit (probe #47b).
        walk.mark_not_user_given(item_id)?;

        if walk.uninteresting.contains(&item_id) {
            continue;
        }

        match item_mode {
            TreeItemMode::Tree => {
                if !(parent_fully_included || pathspec_descend_tree(&child_path, opts.pathspecs)) {
                    continue;
                }
                let child_full =
                    parent_fully_included || pathspec_matches(&child_path, opts.pathspecs);

                if !tree_depth_mode {
                    if active_ancestors.contains(&item_id) {
                        return Err(CliError::fatal(format!(
                            "cycle detected in tree object {item_id} at '{child_path}'"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_exit_code(128));
                    }
                    if walk.fully_walked.contains(&item_id) {
                        continue;
                    }
                    if opts.filter.allows_tree_at_depth(depth) {
                        if walk.insert_emitted(item_id)? {
                            walk.push_object(item_id, child_path.clone(), ObjectType::Tree)?;
                        }
                    } else {
                        walk.record_omitted_oid(item_id)?;
                    }
                    if stack.len() > MAX_OBJECT_WALK_DEPTH {
                        return Err(CliError::fatal(format!(
                            "tree nesting depth at '{child_path}' exceeds maximum allowed depth ({MAX_OBJECT_WALK_DEPTH})"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_exit_code(128));
                    }
                    let sub_limit = walk.budget.tree_read_limit(OBJECT_WALK_CONTEXT)?;
                    let loaded_sub = match source.load_tree_local(&item_id, sub_limit) {
                        Ok(loaded) => loaded,
                        Err(err) if is_missing_object_error(&err) => continue,
                        Err(err) => {
                            return Err(object_load_cli_error(
                                "tree",
                                &item_id,
                                Some(child_path.as_str()),
                                err,
                            ));
                        }
                    };
                    walk.budget
                        .charge_decoded(loaded_sub.raw_bytes, OBJECT_WALK_CONTEXT)?;
                    let frame_bytes = std::mem::size_of::<WalkFrame>()
                        .saturating_add(child_path.len())
                        .saturating_add(tree_items_memory_bytes(&loaded_sub.tree.tree_items))
                        .saturating_add(HASH_SET_ENTRY_BYTES);
                    walk.budget.charge_frame(frame_bytes, OBJECT_WALK_CONTEXT)?;
                    active_ancestors.insert(item_id);
                    stack.push(WalkFrame {
                        tree_id: item_id,
                        prefix: child_path,
                        items: loaded_sub.tree.tree_items,
                        next_idx: 0,
                        fully_included: child_full,
                        child_depth: depth + 1,
                        charged_bytes: frame_bytes,
                    });
                } else {
                    let emit_tree = opts.filter.allows_tree_at_depth(depth);
                    let descend_tree = opts.filter.should_descend_to_child_depth(depth + 1);
                    if !emit_tree && !descend_tree {
                        walk.record_omitted_oid(item_id)?;
                        continue;
                    }
                    if active_ancestors.contains(&item_id) {
                        return Err(CliError::fatal(format!(
                            "cycle detected in tree object {item_id} at '{child_path}'"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_exit_code(128));
                    }
                    if walk
                        .tree_min_depth
                        .get(&item_id)
                        .is_some_and(|&prev| depth >= prev)
                    {
                        continue;
                    }
                    walk.insert_tree_min_depth(item_id, depth)?;
                    if emit_tree {
                        // Under `tree:<depth>`, revisiting the same tree at a
                        // strictly shallower depth re-emits and re-expands it
                        // (Git `list-objects-filter.c:161-241`, probe #45b).
                        walk.insert_emitted(item_id)?;
                        walk.push_object(item_id, child_path.clone(), ObjectType::Tree)?;
                    } else {
                        walk.record_omitted_oid(item_id)?;
                    }
                    if descend_tree {
                        if stack.len() > MAX_OBJECT_WALK_DEPTH {
                            return Err(CliError::fatal(format!(
                                "tree nesting depth at '{child_path}' exceeds maximum allowed depth ({MAX_OBJECT_WALK_DEPTH})"
                            ))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                            .with_exit_code(128));
                        }
                        let sub_limit = walk.budget.tree_read_limit(OBJECT_WALK_CONTEXT)?;
                        let loaded_sub = match source.load_tree_local(&item_id, sub_limit) {
                            Ok(loaded) => loaded,
                            Err(err) if is_missing_object_error(&err) => continue,
                            Err(err) => {
                                return Err(object_load_cli_error(
                                    "tree",
                                    &item_id,
                                    Some(child_path.as_str()),
                                    err,
                                ));
                            }
                        };
                        walk.budget
                            .charge_decoded(loaded_sub.raw_bytes, OBJECT_WALK_CONTEXT)?;
                        let frame_bytes = std::mem::size_of::<WalkFrame>()
                            .saturating_add(child_path.len())
                            .saturating_add(tree_items_memory_bytes(&loaded_sub.tree.tree_items))
                            .saturating_add(HASH_SET_ENTRY_BYTES);
                        walk.budget.charge_frame(frame_bytes, OBJECT_WALK_CONTEXT)?;
                        active_ancestors.insert(item_id);
                        stack.push(WalkFrame {
                            tree_id: item_id,
                            prefix: child_path,
                            items: loaded_sub.tree.tree_items,
                            next_idx: 0,
                            fully_included: child_full,
                            child_depth: depth + 1,
                            charged_bytes: frame_bytes,
                        });
                    }
                }
            }
            // Gitlink/submodule pointer: omitted from `--objects`.
            TreeItemMode::Commit => {}
            _ => {
                if !(parent_fully_included || pathspec_matches(&child_path, opts.pathspecs)) {
                    continue;
                }
                if walk.emitted.contains(&item_id) {
                    continue;
                }
                // t6102 expected-type check: verify blob tree entries actually
                // reference blob objects when present in the object store
                // (missing objects pass through to `--missing=<action>`).
                let tag_limit = walk.budget.tag_read_limit(OBJECT_WALK_CONTEXT)?;
                match source.probe_object_type_local(&item_id, tag_limit) {
                    Ok(ObjectType::Blob) => {}
                    Ok(actual) => {
                        return Err(expected_type_mismatch_error(
                            &item_id,
                            ObjectType::Blob,
                            actual,
                        ));
                    }
                    Err(err) if is_missing_object_error(&err) => {}
                    Err(err) => {
                        return Err(object_load_cli_error(
                            "blob",
                            &item_id,
                            Some(child_path.as_str()),
                            err,
                        ));
                    }
                }
                if allows_blob_with_source(source, opts.filter, &item_id, &child_path, depth, walk)?
                {
                    if walk.insert_emitted(item_id)? {
                        walk.push_object(item_id, child_path, ObjectType::Blob)?;
                    }
                } else {
                    walk.record_omitted_oid(item_id)?;
                }
            }
        }
    }

    Ok(())
}

fn allows_blob_with_source<S: ObjectWalkSource>(
    source: &S,
    filter: &ObjectFilter,
    oid: &ObjectHash,
    path: &str,
    depth: usize,
    walk: &mut ObjectWalkState<'_>,
) -> CliResult<bool> {
    if !filter.is_active() {
        return Ok(true);
    }
    if filter.has_sparse_filter() && !filter.allows_blob_sparse_path(path) {
        return Ok(false);
    }
    // Check cheap non-size predicates via a lightweight path first; only query
    // decoded blob size when `blob:limit` is actually active.
    if let Some(limit) = filter.min_tree_depth_limit()
        && depth >= limit
    {
        return Ok(false);
    }
    let size_opt = if let Some(cached) = walk.blob_size_cache.get(oid) {
        *cached
    } else {
        // Defer storage lookup unless needed by calling `filter.allows_blob_with_size`.
        return allows_blob_lazy(source, filter, oid, depth, walk);
    };
    Ok(filter.allows_blob_with_known_size(size_opt, depth))
}

fn allows_blob_lazy<S: ObjectWalkSource>(
    source: &S,
    filter: &ObjectFilter,
    oid: &ObjectHash,
    depth: usize,
    walk: &mut ObjectWalkState<'_>,
) -> CliResult<bool> {
    let Some(limit) = filter.blob_size_limit_if_otherwise_allowed(depth) else {
        return Ok(filter.allows_blob_without_size_limit(depth));
    };
    let size_opt = source.decoded_blob_size_local(oid).map_err(|error| {
        CliError::fatal(format!(
            "failed to inspect blob {oid} for --filter: {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128)
    })?;
    walk.insert_blob_size(*oid, size_opt)?;
    Ok(match size_opt {
        Some(size) => size < limit,
        // Missing blob: keep for downstream `--missing=<action>` batch probe.
        None => true,
    })
}

/// A path is "under" a pathspec when it equals, or is nested below, one of the
/// limit paths (a trailing `/` on the pathspec is ignored; `.`/`` match all).
pub(super) fn pathspec_matches(path: &str, pathspecs: &[String]) -> bool {
    pathspecs.iter().any(|spec| {
        let spec = spec.trim_end_matches('/');
        spec.is_empty() || spec == "." || path == spec || path.starts_with(&format!("{spec}/"))
    })
}

/// A tree should be descended into when it is under a pathspec OR an ancestor
/// of one (i.e. some pathspec lives inside it), so the walk reaches matches
/// below while pruning unrelated sibling subtrees.
pub(super) fn pathspec_descend_tree(path: &str, pathspecs: &[String]) -> bool {
    if path.is_empty() {
        return true; // the root tree is the ancestor of every pathspec
    }
    pathspecs.iter().any(|spec| {
        let spec = spec.trim_end_matches('/');
        spec.is_empty()
            || spec == "."
            || path == spec
            || path.starts_with(&format!("{spec}/"))
            || spec.starts_with(&format!("{path}/"))
    })
}
