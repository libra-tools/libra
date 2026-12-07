//! Index ↔ tree plumbing: the single source of truth for converting the index
//! into a nested Git tree and reading a tree back into an index.
//!
//! `git write-tree` / `read-tree`, and the tree-building steps of `merge` /
//! `cherry-pick`, all go through [`write_tree_from_index`] so there is exactly
//! one nested-tree construction rule in the tree. The builder handles arbitrary
//! nesting, **including intermediate directories that contain no direct files**
//! (e.g. `a/b/c.txt` where nothing lives directly in `a` or `a/b`) — a case the
//! earlier per-command builders mishandled.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            ObjectTrait,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};

use crate::utils::{client_storage::ClientStorage, tree::sort_tree_items_for_git, util};

/// Maximum tree nesting depth permitted during tree expansion and building.
pub const MAX_TREE_DEPTH: usize = 4096;

/// Maximum total tree entries visited during a single tree expansion.
pub const MAX_TREE_ENTRIES: usize = 1_000_000;

/// Read-only object lookup needed by tree-flattening helpers.
///
/// Implemented for [`ClientStorage`] and custom read-only dry-run adapters
/// (such as ephemeral-cache remote storage for `read-tree -n`).
pub trait TreeObjectReader {
    fn get_tree_object(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError>;

    /// Read a tree object while enforcing a strict maximum decoded payload size
    /// (`max_bytes`) before or during reading and decompression.
    ///
    /// Storage-backed readers (such as [`ClientStorage`]) enforce `max_bytes`
    /// at the local/remote/tiered storage and decompression layer so oversized
    /// tree objects fail closed before materializing their full payload.
    fn get_tree_object_bounded(
        &self,
        object_id: &ObjectHash,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, ObjectType), GitError> {
        let (data, obj_type) = self.get_tree_object(object_id)?;
        if data.len() > max_bytes {
            return Err(GitError::InvalidObjectInfo(format!(
                "tree object {object_id} exceeds raw tree-object byte budget ({} > {max_bytes} bytes)",
                data.len()
            )));
        }
        Ok((data, obj_type))
    }
}

impl TreeObjectReader for ClientStorage {
    fn get_tree_object(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        self.get_typed(object_id)
    }

    fn get_tree_object_bounded(
        &self,
        object_id: &ObjectHash,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, ObjectType), GitError> {
        let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        self.get_typed_with_limit(object_id, limit)
    }
}

/// Errors from the index ↔ tree plumbing. Domain-specific so callers can map to
/// their own error type with `.to_string()` without parsing strings.
#[derive(Debug, thiserror::Error)]
pub enum TreePlumbingError {
    /// An index entry carried a file-type mode the tree format cannot represent.
    #[error("unsupported file mode {mode:#o} for index entry '{path}'")]
    UnsupportedMode { path: String, mode: u32 },
    /// An index entry points at an object that cannot be read.
    #[error(
        "index entry '{path}' points to missing or unreadable {expected} object {object}: {detail}"
    )]
    MissingOrUnreadableObject {
        path: String,
        object: ObjectHash,
        expected: ObjectType,
        detail: String,
    },
    /// An index entry points at an object whose type does not match the mode.
    #[error(
        "index entry '{path}' points to {object}, expected {expected} object but found {actual}"
    )]
    WrongObjectType {
        path: String,
        object: ObjectHash,
        expected: ObjectType,
        actual: ObjectType,
    },
    /// A path could not be represented as UTF-8.
    #[error("non-UTF-8 path in index: {0}")]
    NonUtf8Path(String),
    /// A tree object could not be (de)serialized or built.
    #[error("tree object error: {0}")]
    Tree(String),
    /// The object store rejected a read or write.
    #[error("object store error: {0}")]
    Storage(String),
}

/// Errors specific to single-tree `read-tree --prefix=<prefix>` mapping
/// (issues/543 RT-04). Kept distinct from [`TreePlumbingError`] so existing
/// exhaustive `write-tree` callers remain unaffected.
#[derive(Debug, thiserror::Error)]
pub enum ReadTreePrefixError {
    /// The `--prefix` value is outside the repository index path space.
    #[error("{0}")]
    InvalidPrefix(String),
    /// A prefixed tree entry overlaps an existing entry in the index.
    #[error("Entry '{new_path}' overlaps with '{existing_path}'.  Cannot bind.")]
    PrefixOverlap {
        new_path: String,
        existing_path: String,
    },
    /// The current index contains unmerged stages (1–3).
    #[error("You need to resolve your current index first")]
    UnmergedIndex,
    /// Underlying tree-plumbing error while flattening the tree.
    #[error(transparent)]
    Plumbing(#[from] TreePlumbingError),
}

/// Errors specific to multi-tree `read-tree -m` 2-way and 3-way index merges
/// (`PLM-07` / `DEFER-RT-02`).
#[derive(Debug, thiserror::Error)]
pub enum ReadTreeMergeError {
    /// The current index contains unmerged stages (1–3).
    #[error("You need to resolve your current index first")]
    UnmergedIndex,
    /// A staged local modification conflicts with the requested tree merge.
    #[error("Entry '{path}' not uptodate. Cannot merge.")]
    EntryNotUpToDate { path: String },
    /// A staged entry or file/directory overlap would be overwritten by the merge.
    #[error("Entry '{path}' would be overwritten by merge. Cannot merge.")]
    EntryWouldBeOverwritten { path: String },
    /// Underlying tree-plumbing error while flattening one of the trees.
    #[error(transparent)]
    Plumbing(#[from] TreePlumbingError),
}

impl From<std::io::Error> for TreePlumbingError {
    fn from(error: std::io::Error) -> Self {
        TreePlumbingError::Storage(error.to_string())
    }
}

impl From<GitError> for TreePlumbingError {
    fn from(error: GitError) -> Self {
        TreePlumbingError::Storage(error.to_string())
    }
}

/// One tree entry computed read-only from the index by
/// [`compute_tree_ids_from_index`] (ADR-RL-07 / RL-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputedIndexTree {
    /// Worktree-relative directory path (`""` for the root tree, `"foo"` for `foo`, etc.).
    pub path: String,
    /// Computed Git tree object ID. When `has_unclean_descendant` is `false`,
    /// this equals the exact tree ID `write_tree_from_index` would produce.
    pub id: ObjectHash,
    /// True when this directory or any descendant contains an unmerged entry
    /// (stage 1..=3) or an intent-to-add entry (Git's cache-tree invalidation).
    pub has_unclean_descendant: bool,
}

/// Read-only counterpart of [`write_tree_from_index`] (ADR-RL-07 / RL-10).
///
/// Computes the Git tree ID of the root directory and every directory implied
/// by the index using the exact same nested-tree construction rules as
/// [`write_tree_from_leaves`], **without opening object storage or writing any
/// tree objects**. Directories (and their ancestors) containing unmerged
/// conflict stages (1..=3) or intent-to-add entries are flagged with
/// `has_unclean_descendant = true`. Results are returned in pre-order (root
/// `""` first, parent directories before their descendants).
pub fn compute_tree_ids_from_index(
    index: &Index,
) -> Result<Vec<ComputedIndexTree>, TreePlumbingError> {
    compute_tree_ids_from_index_with_limits(index, MAX_TREE_DEPTH, MAX_TREE_ENTRIES)
}

/// Compute the root Git tree object ID of `index` in memory without opening
/// object storage or writing any loose/packed objects (plan-20261019 MC-25).
///
/// Wraps [`compute_tree_ids_from_index`] so it shares the exact stage-0 entry
/// filtering (skipping `intent_to_add` entries) and nested-tree construction
/// rules with [`write_tree_from_index`].
pub fn compute_tree_id_from_index(index: &Index) -> Result<ObjectHash, TreePlumbingError> {
    let trees = compute_tree_ids_from_index(index)?;
    trees
        .into_iter()
        .find(|entry| entry.path.is_empty())
        .map(|entry| entry.id)
        .ok_or_else(|| TreePlumbingError::Tree("missing root tree entry".to_string()))
}

fn mark_ancestors_unclean(
    dir: &Path,
    all_dirs: &mut HashSet<PathBuf>,
    unclean_dirs: &mut HashSet<PathBuf>,
) {
    unclean_dirs.insert(PathBuf::new());
    all_dirs.insert(PathBuf::new());
    let mut current = Some(dir);
    while let Some(path) = current {
        if path.as_os_str().is_empty() {
            break;
        }
        unclean_dirs.insert(path.to_path_buf());
        all_dirs.insert(path.to_path_buf());
        current = path.parent();
    }
}

fn compute_tree_ids_from_index_with_limits(
    index: &Index,
    max_depth: usize,
    max_entries: usize,
) -> Result<Vec<ComputedIndexTree>, TreePlumbingError> {
    let mut entries_map: HashMap<PathBuf, Vec<TreeItem>> = HashMap::new();
    let mut all_dirs: HashSet<PathBuf> = HashSet::new();
    let mut unclean_dirs: HashSet<PathBuf> = HashSet::new();
    let mut clean_populated_dirs: HashSet<PathBuf> = HashSet::new();
    let mut total_entries: usize = 0;

    all_dirs.insert(PathBuf::new());

    for entry in index.tracked_entries(0) {
        let path = PathBuf::from(&entry.name);
        let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        if parent.components().count() > max_depth {
            return Err(TreePlumbingError::Tree(format!(
                "path '{}' exceeds maximum tree depth ({max_depth})",
                path.display()
            )));
        }
        if entry.flags.intent_to_add {
            mark_ancestors_unclean(&parent, &mut all_dirs, &mut unclean_dirs);
            continue;
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| TreePlumbingError::NonUtf8Path(path.display().to_string()))?
            .to_string();
        let mode = index_mode_to_tree_mode(entry.mode, &entry.name)?;
        charge_tree_build_entry(&mut total_entries, max_entries)?;
        ensure_ancestor_dirs_bounded(&mut entries_map, &parent, &mut total_entries, max_entries)?;
        // Track every directory containing at least one clean stage-0 entry or descendant.
        let mut cur = Some(parent.as_path());
        while let Some(dir) = cur {
            if dir.as_os_str().is_empty() {
                break;
            }
            all_dirs.insert(dir.to_path_buf());
            clean_populated_dirs.insert(dir.to_path_buf());
            cur = dir.parent();
        }
        entries_map
            .entry(parent)
            .or_default()
            .push(TreeItem::new(mode, entry.hash, name));
    }

    for stage in 1u8..=3 {
        for entry in index.tracked_entries(stage) {
            let path = PathBuf::from(&entry.name);
            let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
            if parent.components().count() > max_depth {
                return Err(TreePlumbingError::Tree(format!(
                    "path '{}' exceeds maximum tree depth ({max_depth})",
                    path.display()
                )));
            }
            mark_ancestors_unclean(&parent, &mut all_dirs, &mut unclean_dirs);
        }
    }

    let mut subdirs: Vec<PathBuf> = all_dirs
        .iter()
        .filter(|path| !path.as_os_str().is_empty())
        .cloned()
        .collect();
    subdirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut computed_ids: HashMap<PathBuf, ObjectHash> = HashMap::with_capacity(all_dirs.len());
    for subdir in subdirs {
        let items = entries_map.remove(&subdir).unwrap_or_default();
        let tree = build_tree_object(items)?;
        computed_ids.insert(subdir.clone(), tree.id);

        if clean_populated_dirs.contains(&subdir) {
            let name = subdir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| TreePlumbingError::NonUtf8Path(subdir.display().to_string()))?
                .to_string();
            let parent = subdir
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .to_path_buf();
            entries_map.entry(parent).or_default().push(TreeItem::new(
                TreeItemMode::Tree,
                tree.id,
                name,
            ));
        }
    }

    let root_items = entries_map.remove(Path::new("")).unwrap_or_default();
    let root_tree = build_tree_object(root_items)?;
    computed_ids.insert(PathBuf::new(), root_tree.id);

    // Emit in strict pre-order (parent immediately followed by its subtree
    // descendants): compare normalized path-segment lists lexicographically.
    let mut ordered_dirs: Vec<(PathBuf, String)> = Vec::with_capacity(all_dirs.len());
    for dir in all_dirs {
        let path_str = if dir.as_os_str().is_empty() {
            String::new()
        } else {
            dir.to_str()
                .ok_or_else(|| TreePlumbingError::NonUtf8Path(dir.display().to_string()))?
                .replace('\\', "/")
        };
        ordered_dirs.push((dir, path_str));
    }
    ordered_dirs.sort_by(|(_, a), (_, b)| {
        let a_iter = (!a.is_empty()).then(|| a.split('/')).into_iter().flatten();
        let b_iter = (!b.is_empty()).then(|| b.split('/')).into_iter().flatten();
        a_iter.cmp(b_iter)
    });

    let mut result = Vec::with_capacity(ordered_dirs.len());
    for (dir, path_str) in ordered_dirs {
        let id = computed_ids.get(&dir).copied().unwrap_or(root_tree.id);
        let has_unclean_descendant = unclean_dirs.contains(&dir);
        result.push(ComputedIndexTree {
            path: path_str,
            id,
            has_unclean_descendant,
        });
    }
    Ok(result)
}

/// Build a nested Git tree from the index's stage-0 entries, writing every tree
/// object (root and subtrees) to the object store, and return the root tree's
/// object id. An empty index yields the canonical empty tree. File modes are
/// preserved (regular / executable / symlink / gitlink) and the object format
/// (SHA-1 / SHA-256) follows the process hash kind, since the tree id is derived
/// from the serialized tree bytes.
pub fn write_tree_from_index(index: &Index) -> Result<ObjectHash, TreePlumbingError> {
    write_tree_from_index_with(index, false)
}

/// [`write_tree_from_index`] with the `write-tree --missing-ok` escape valve
/// (plan-20260714 PD-05, Git parity): `missing_ok` skips ONLY the
/// blob-existence half of the preflight — the tree is still written with the
/// recorded object ids. Mistyped objects, unreadable (corrupt) objects, and
/// missing subtree objects keep failing closed. The `commit` / `merge` /
/// `cherry-pick` paths deliberately stay on the strict entry point and never
/// expose this valve.
pub fn write_tree_from_index_with(
    index: &Index,
    missing_ok: bool,
) -> Result<ObjectHash, TreePlumbingError> {
    validate_index_objects_with(index, missing_ok)?;

    let mut leaves = Vec::new();
    for path in index.tracked_files() {
        let key = path
            .to_str()
            .ok_or_else(|| TreePlumbingError::NonUtf8Path(path.display().to_string()))?;
        let Some(entry) = index.get(key, 0) else {
            continue;
        };
        // WT-07 (ADR-WT-05): Git's cache-tree never writes an intent-to-add
        // entry into a tree — the empty blob is only a placeholder for a new
        // file. Skipping it here is what keeps `write-tree` and every commit
        // path from recording an empty file and losing the user's content.
        if entry.flags.intent_to_add {
            continue;
        }
        let mode = index_mode_to_tree_mode(entry.mode, key)?;
        leaves.push((path, mode, entry.hash));
    }
    write_tree_from_leaves(leaves)
}

/// Validate the object ids referenced by every stage-0 index entry before any
/// tree or commit object is written. Gitlinks (`160000`) intentionally are not
/// checked: their ids belong to the submodule repository, not necessarily this
/// object database.
pub fn validate_index_objects(index: &Index) -> Result<(), TreePlumbingError> {
    validate_index_objects_with(index, false)
}

/// [`validate_index_objects`] with the PD-05 `--missing-ok` escape valve:
/// when `missing_ok` is set, an ABSENT object behind a blob-typed entry
/// (regular / executable / symlink) is tolerated — Git's
/// `write-tree --missing-ok` semantics. Everything else keeps failing
/// closed: unreadable/corrupt objects, missing subtree objects, and objects
/// whose type does not match the entry mode.
pub fn validate_index_objects_with(
    index: &Index,
    missing_ok: bool,
) -> Result<(), TreePlumbingError> {
    let storage = util::objects_storage()?;
    // Intent-to-add entries never reach a tree, so their placeholder object
    // does not need to exist. Excluding them keeps the preflight aligned with
    // `write_tree_from_leaves` (WT-07).
    let entries: Vec<&IndexEntry> = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| !entry.flags.intent_to_add)
        .collect();

    // Fast path: one batched type probe resolves every entry that is present and
    // correctly typed — in a healthy repository, the whole index. Local storage
    // answers it from loose/pack headers, so no object body is read; the
    // alternative is one full object read per entry, which dominates a commit on a
    // large index. Anything the probe cannot answer (an absent object, or a backend
    // that cannot probe cheaply) falls through to the per-object read below, so the
    // error surface and the `missing_ok` valve are unchanged.
    let probed = storage
        .get_object_types_bounded_many(&entries.iter().map(|entry| entry.hash).collect::<Vec<_>>())
        .ok();

    for entry in entries.iter() {
        let mode = index_mode_to_tree_mode(entry.mode, &entry.name)?;
        let Some(expected) = expected_object_type(mode) else {
            continue;
        };
        match probed.as_ref().and_then(|found| found.get(&entry.hash)) {
            // Already answered with the expected type: nothing left to check.
            Some(actual) if *actual == expected => continue,
            // Answered with a different type: a real mismatch, reported exactly as
            // the slow path below reports it.
            Some(actual) => {
                return Err(TreePlumbingError::WrongObjectType {
                    path: entry.name.clone(),
                    object: entry.hash,
                    expected,
                    actual: *actual,
                });
            }
            // Not answered (absent, or the probe was unavailable): let the original
            // read produce the exact error, including the `missing_ok` exemption.
            None => {}
        }
        let actual = match storage.get_object_type(&entry.hash) {
            Ok(actual) => actual,
            // PD-05: only "the object does not exist" is excusable, and only
            // for blob-typed entries; read/corruption failures stay fatal so
            // the valve never masks a damaged object store.
            Err(GitError::ObjectNotFound(_)) if missing_ok && expected == ObjectType::Blob => {
                continue;
            }
            Err(error) => {
                return Err(TreePlumbingError::MissingOrUnreadableObject {
                    path: entry.name.clone(),
                    object: entry.hash,
                    expected,
                    detail: error.to_string(),
                });
            }
        };
        if actual != expected {
            return Err(TreePlumbingError::WrongObjectType {
                path: entry.name.clone(),
                object: entry.hash,
                expected,
                actual,
            });
        }
    }

    Ok(())
}

fn expected_object_type(mode: TreeItemMode) -> Option<ObjectType> {
    match mode {
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => {
            Some(ObjectType::Blob)
        }
        TreeItemMode::Tree => Some(ObjectType::Tree),
        TreeItemMode::Commit => None,
    }
}

/// Build a nested Git tree from a flat list of leaf entries `(full path, mode,
/// object id)`, writing every tree object (root and subtrees) and returning the
/// root tree id. This is the shared core used by [`write_tree_from_index`] and
/// by the tree-building steps of `merge` / `cherry-pick`, so there is one
/// nested-tree construction rule. Intermediate directories with no direct files
/// are handled. An empty list yields the canonical empty tree.
pub fn write_tree_from_leaves(
    leaves: impl IntoIterator<Item = (PathBuf, TreeItemMode, ObjectHash)>,
) -> Result<ObjectHash, TreePlumbingError> {
    write_tree_from_leaves_with_limits(leaves, MAX_TREE_DEPTH, MAX_TREE_ENTRIES)
}

/// [`write_tree_from_leaves`] with explicit `max_depth` and `max_entries` caps.
///
/// Counts both input leaf entries and every generated intermediate directory
/// entry before opening object storage or persisting any tree object.
pub fn write_tree_from_leaves_with_limits(
    leaves: impl IntoIterator<Item = (PathBuf, TreeItemMode, ObjectHash)>,
    max_depth: usize,
    max_entries: usize,
) -> Result<ObjectHash, TreePlumbingError> {
    write_tree_from_leaves_with_storage_and_limits(leaves, max_depth, max_entries, || {
        util::objects_storage().map_err(TreePlumbingError::from)
    })
}

fn write_tree_from_leaves_with_storage_and_limits(
    leaves: impl IntoIterator<Item = (PathBuf, TreeItemMode, ObjectHash)>,
    max_depth: usize,
    max_entries: usize,
    open_storage: impl FnOnce() -> Result<ClientStorage, TreePlumbingError>,
) -> Result<ObjectHash, TreePlumbingError> {
    let mut entries_map: HashMap<PathBuf, Vec<TreeItem>> = HashMap::new();
    let mut total_entries: usize = 0;

    for (path, mode, id) in leaves {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| TreePlumbingError::NonUtf8Path(path.display().to_string()))?
            .to_string();
        let parent = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        if parent.components().count() > max_depth {
            return Err(TreePlumbingError::Tree(format!(
                "path '{}' exceeds maximum tree depth ({max_depth})",
                path.display()
            )));
        }
        // Charge the leaf entry itself before mutating `entries_map`.
        charge_tree_build_entry(&mut total_entries, max_entries)?;
        // Register every ancestor directory and charge each newly generated
        // intermediate directory entry (one subtree entry will be inserted into
        // its parent directory during bottom-up tree construction).
        ensure_ancestor_dirs_bounded(&mut entries_map, &parent, &mut total_entries, max_entries)?;
        entries_map
            .entry(parent)
            .or_default()
            .push(TreeItem::new(mode, id, name));
    }

    let storage = open_storage()?;
    build_tree_iteratively(&mut entries_map, &storage)
}

fn charge_tree_build_entry(
    total_entries: &mut usize,
    max_entries: usize,
) -> Result<(), TreePlumbingError> {
    *total_entries = total_entries.saturating_add(1);
    if *total_entries > max_entries {
        return Err(TreePlumbingError::Tree(format!(
            "tree construction exceeds maximum entry count ({max_entries})"
        )));
    }
    Ok(())
}

/// Read a tree (by object id) into a fresh [`Index`], flattening nested subtrees
/// into stage-0 entries keyed by their full path. Blob sizes are not populated
/// (the tree carries no size); the tree id round-trips regardless because a tree
/// is derived from `(mode, id, name)` only. This is the index half of
/// `read-tree` — it does **not** touch the working tree.
/// Merge a tree into an existing index (Git's `read-tree -m` single-tree
/// form): tree entries are added or replaced through
/// `index_ext::update_preserving_flags` so the replaced entry's v3 extended
/// flags survive, and index entries the tree does not mention are kept.
pub fn merge_tree_into_index(
    tree_id: &ObjectHash,
    index: &mut Index,
) -> Result<(), TreePlumbingError> {
    let storage = util::objects_storage()?;
    merge_tree_into_index_with_storage(tree_id, index, &storage)
}

/// [`merge_tree_into_index`] backed by a caller-provided [`ClientStorage`]
/// handle (used by read-only dry-run paths that must not trigger SQLite
/// connection setup or schema upgrades).
pub fn merge_tree_into_index_with_storage(
    tree_id: &ObjectHash,
    index: &mut Index,
    storage: &ClientStorage,
) -> Result<(), TreePlumbingError> {
    merge_tree_into_index_with_reader(tree_id, index, storage)
}

/// [`merge_tree_into_index`] backed by any [`TreeObjectReader`].
pub fn merge_tree_into_index_with_reader<R: TreeObjectReader>(
    tree_id: &ObjectHash,
    index: &mut Index,
    reader: &R,
) -> Result<(), TreePlumbingError> {
    let mut files: Vec<(String, TreeItem)> = Vec::new();
    collect_tree_leaves_with_reader(tree_id, "", reader, &mut files)?;
    for (path, item) in files {
        let mut entry = IndexEntry::new_from_blob(path, item.id, 0);
        entry.mode = tree_mode_to_index_mode(item.mode);
        crate::utils::index_ext::update_preserving_flags(index, entry);
    }
    Ok(())
}

pub fn read_tree_into_index(tree_id: &ObjectHash) -> Result<Index, TreePlumbingError> {
    let storage = util::objects_storage()?;
    read_tree_into_index_with_storage(tree_id, &storage)
}

/// [`read_tree_into_index`] backed by a caller-provided [`ClientStorage`]
/// handle.
pub fn read_tree_into_index_with_storage(
    tree_id: &ObjectHash,
    storage: &ClientStorage,
) -> Result<Index, TreePlumbingError> {
    read_tree_into_index_with_reader(tree_id, storage)
}

/// [`read_tree_into_index`] backed by any [`TreeObjectReader`].
pub fn read_tree_into_index_with_reader<R: TreeObjectReader>(
    tree_id: &ObjectHash,
    reader: &R,
) -> Result<Index, TreePlumbingError> {
    let mut files: Vec<(String, TreeItem)> = Vec::new();
    collect_tree_leaves_with_reader(tree_id, "", reader, &mut files)?;

    let mut index = Index::new();
    for (path, item) in files {
        let mut entry = IndexEntry::new_from_blob(path, item.id, 0);
        entry.mode = tree_mode_to_index_mode(item.mode);
        index.add(entry);
    }
    Ok(index)
}

/// Normalize and validate a single-tree `read-tree --prefix=<prefix>` argument
/// (issues/543 RT-04). Rejects leading `/`, `..`, `.`, empty path segments,
/// backslashes/NUL, and repository metadata roots (`.libra`/`.git`).
///
/// Both `sub/` and `sub` normalize to `"sub"`; an empty `""` normalizes to
/// `""` (root insertion, subject to overlap checking against existing entries).
pub fn normalize_read_tree_prefix(raw: &str) -> Result<String, ReadTreePrefixError> {
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ReadTreePrefixError::InvalidPrefix(
            "Invalid prefix, prefix cannot start with '/'".to_string(),
        ));
    }
    if raw.is_empty() {
        return Ok(String::new());
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ReadTreePrefixError::InvalidPrefix(
            "Invalid prefix, prefix cannot start with '/'".to_string(),
        ));
    }
    for (idx, segment) in trimmed.split('/').enumerate() {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('\\')
            || segment.contains('\0')
            || (idx == 0
                && (segment.eq_ignore_ascii_case(".libra") || segment.eq_ignore_ascii_case(".git")))
        {
            return Err(ReadTreePrefixError::InvalidPrefix(format!(
                "invalid path '{raw}'"
            )));
        }
    }
    Ok(trimmed.to_string())
}

fn clone_index_entry(entry: &IndexEntry) -> IndexEntry {
    IndexEntry {
        ctime: entry.ctime.clone(),
        mtime: entry.mtime.clone(),
        dev: entry.dev,
        ino: entry.ino,
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        size: entry.size,
        hash: entry.hash,
        flags: git_internal::internal::index::Flags {
            assume_valid: entry.flags.assume_valid,
            extended: entry.flags.extended,
            stage: entry.flags.stage,
            name_length: entry.flags.name_length,
            skip_worktree: entry.flags.skip_worktree,
            intent_to_add: entry.flags.intent_to_add,
        },
        name: entry.name.clone(),
    }
}

/// Read a single tree into a clone of `current` under `prefix` without
/// mutating `current` on error (issues/543 RT-04).
///
/// Reuses `collect_tree_leaves_with_storage` as the single tree-flattening source of
/// truth. Rejects unmerged indices (stages 1–3), invalid prefixes, and any
/// exact or file/directory overlap with existing stage-0 index entries.
/// Returns the resulting [`Index`] and the list of newly inserted paths.
pub fn read_tree_into_index_with_prefix(
    tree_id: &ObjectHash,
    prefix: &str,
    current: &Index,
) -> Result<(Index, Vec<String>), ReadTreePrefixError> {
    let storage = util::objects_storage().map_err(TreePlumbingError::from)?;
    read_tree_into_index_with_prefix_and_storage(tree_id, prefix, current, &storage)
}

/// [`read_tree_into_index_with_prefix`] backed by a caller-provided
/// [`ClientStorage`] handle.
pub fn read_tree_into_index_with_prefix_and_storage(
    tree_id: &ObjectHash,
    prefix: &str,
    current: &Index,
    storage: &ClientStorage,
) -> Result<(Index, Vec<String>), ReadTreePrefixError> {
    read_tree_into_index_with_prefix_and_reader(tree_id, prefix, current, storage)
}

/// [`read_tree_into_index_with_prefix`] backed by any [`TreeObjectReader`].
pub fn read_tree_into_index_with_prefix_and_reader<R: TreeObjectReader>(
    tree_id: &ObjectHash,
    prefix: &str,
    current: &Index,
    reader: &R,
) -> Result<(Index, Vec<String>), ReadTreePrefixError> {
    let normalized = normalize_read_tree_prefix(prefix)?;
    if (1..=3).any(|stage| !current.tracked_entries(stage).is_empty()) {
        return Err(ReadTreePrefixError::UnmergedIndex);
    }

    let mut files: Vec<(String, TreeItem)> = Vec::new();
    collect_tree_leaves_with_reader(tree_id, &normalized, reader, &mut files)?;

    let existing_paths: Vec<String> = current
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();

    for (new_path, _) in &files {
        for segment in new_path.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.contains('\\')
                || segment.contains('\0')
            {
                return Err(ReadTreePrefixError::InvalidPrefix(format!(
                    "invalid path '{new_path}'"
                )));
            }
        }
        let new_rel = Path::new(new_path);
        for existing in &existing_paths {
            if crate::utils::worktree::paths_conflict(new_rel, Path::new(existing)) {
                return Err(ReadTreePrefixError::PrefixOverlap {
                    new_path: new_path.clone(),
                    existing_path: existing.clone(),
                });
            }
        }
    }

    let mut next = Index::new();
    for entry in current.tracked_entries(0) {
        next.add(clone_index_entry(entry));
    }
    let mut added_paths = Vec::with_capacity(files.len());
    for (path, item) in files {
        let mut entry = IndexEntry::new_from_blob(path.clone(), item.id, 0);
        entry.mode = tree_mode_to_index_mode(item.mode);
        next.add(entry);
        added_paths.push(path);
    }
    Ok((next, added_paths))
}

fn flatten_tree_specs_with_reader<R: TreeObjectReader>(
    tree_id: &ObjectHash,
    reader: &R,
) -> Result<BTreeMap<String, (ObjectHash, u32)>, TreePlumbingError> {
    let mut files: Vec<(String, TreeItem)> = Vec::new();
    collect_tree_leaves_with_reader(tree_id, "", reader, &mut files)?;
    let mut map = BTreeMap::new();
    for (path, item) in files {
        map.insert(path, (item.id, tree_mode_to_index_mode(item.mode)));
    }
    Ok(map)
}

fn make_stage_index_entry(
    path: String,
    spec: (ObjectHash, u32),
    stage: u8,
    skip_worktree: bool,
) -> IndexEntry {
    let mut entry = IndexEntry::new_from_blob(path, spec.0, 0);
    entry.mode = spec.1;
    entry.flags.stage = stage;
    if stage == 0 && skip_worktree {
        entry.flags.skip_worktree = true;
        entry.flags.extended = entry.flags.extended_word().is_some();
    }
    entry
}

fn check_stage0_path_conflicts(index: &Index) -> Result<(), ReadTreeMergeError> {
    let paths: Vec<String> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();
    let path_set: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
    for path in &paths {
        for (idx, byte) in path.bytes().enumerate() {
            if byte == b'/' && path_set.contains(&path[..idx]) {
                return Err(ReadTreeMergeError::EntryWouldBeOverwritten { path: path.clone() });
            }
        }
    }
    Ok(())
}

/// Perform Git's 2-tree fast-forward merge (`read-tree -m <old_tree> <new_tree>`)
/// into a new [`Index`] without mutating `current` (`PLM-07` / `DEFER-RT-02`).
///
/// Follows Git's `unpack-trees.c::twoway_merge` rules:
/// - Rejects unmerged `current` indices (`stages 1..=3`).
/// - Preserves local staged entries (and stat cache/flags) when `old_tree == new_tree`,
///   when `current == new_tree`, or when the path is absent from both trees.
/// - Fast-forwards `current == old_tree` entries to `new_tree` (preserving `skip_worktree`).
/// - Rejects conflicting staged changes (`EntryNotUpToDate` / `EntryWouldBeOverwritten`).
pub fn twoway_merge_trees_into_index_with_reader<R: TreeObjectReader>(
    old_tree: &ObjectHash,
    new_tree: &ObjectHash,
    current: &Index,
    reader: &R,
) -> Result<Index, ReadTreeMergeError> {
    if (1..=3).any(|stage| !current.tracked_entries(stage).is_empty()) {
        return Err(ReadTreeMergeError::UnmergedIndex);
    }
    let old_map = flatten_tree_specs_with_reader(old_tree, reader)?;
    let new_map = flatten_tree_specs_with_reader(new_tree, reader)?;
    let mut cur_map: BTreeMap<String, &IndexEntry> = BTreeMap::new();
    for entry in current.tracked_entries(0) {
        cur_map.insert(entry.name.clone(), entry);
    }

    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    for path in cur_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in old_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in new_map.keys() {
        all_paths.insert(path.as_str());
    }

    let mut next = Index::new();
    for path in all_paths {
        let cur = cur_map.get(path).copied();
        let old = old_map.get(path).copied();
        let new = new_map.get(path).copied();
        let cur_spec = cur.map(|e| (e.hash, e.mode));

        match (cur, old, new) {
            (None, None, None) => {}
            // Case 1: added only in new_tree.
            (None, None, Some(m)) => {
                next.add(make_stage_index_entry(path.to_string(), m, 0, false));
            }
            // Case 2/3: absent from index and new_tree.
            (None, Some(_), None) => {}
            // Case 4/5: absent from index (staged deletion), present in old and new.
            (None, Some(h), Some(m)) => {
                if h == m {
                    // Preserve staged deletion when old == new.
                } else {
                    return Err(ReadTreeMergeError::EntryWouldBeOverwritten {
                        path: path.to_string(),
                    });
                }
            }
            // Case 6/7: locally added in index, absent from both trees.
            (Some(i), None, None) => {
                next.add(clone_index_entry(i));
            }
            // Case 8/9: present in index and new_tree, absent from old_tree.
            (Some(i), None, Some(m)) => {
                if cur_spec == Some(m) {
                    next.add(clone_index_entry(i));
                } else {
                    return Err(ReadTreeMergeError::EntryWouldBeOverwritten {
                        path: path.to_string(),
                    });
                }
            }
            // Case 10/11: present in index and old_tree, deleted in new_tree.
            (Some(_), Some(h), None) => {
                if cur_spec == Some(h) {
                    // Clean deletion from new_tree.
                } else {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
            }
            // Case 12..21: present in all three.
            (Some(i), Some(h), Some(m)) => {
                if h == m || cur_spec == Some(m) {
                    // Carry local index entry across unchanged or already-matching target.
                    next.add(clone_index_entry(i));
                } else if cur_spec == Some(h) {
                    next.add(make_stage_index_entry(
                        path.to_string(),
                        m,
                        0,
                        i.flags.skip_worktree,
                    ));
                } else {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
            }
        }
    }

    check_stage0_path_conflicts(&next)?;
    Ok(next)
}

/// Perform Git's 3-tree merge (`read-tree -m <base> <ours> <theirs>`) into a
/// new [`Index`] without mutating `current` (`PLM-07` / `DEFER-RT-02`).
///
/// Resolves trivial paths directly into stage 0 and records divergent or
/// non-aggressive deletion paths as unmerged stages 1 (`base`), 2 (`ours`),
/// and 3 (`theirs`), matching Git's `unpack-trees.c::threeway_merge`.
pub fn threeway_merge_trees_into_index_with_reader<R: TreeObjectReader>(
    base_tree: &ObjectHash,
    ours_tree: &ObjectHash,
    theirs_tree: &ObjectHash,
    current: &Index,
    reader: &R,
) -> Result<Index, ReadTreeMergeError> {
    if (1..=3).any(|stage| !current.tracked_entries(stage).is_empty()) {
        return Err(ReadTreeMergeError::UnmergedIndex);
    }
    let base_map = flatten_tree_specs_with_reader(base_tree, reader)?;
    let ours_map = flatten_tree_specs_with_reader(ours_tree, reader)?;
    let theirs_map = flatten_tree_specs_with_reader(theirs_tree, reader)?;
    let mut cur_map: BTreeMap<String, &IndexEntry> = BTreeMap::new();
    for entry in current.tracked_entries(0) {
        cur_map.insert(entry.name.clone(), entry);
    }
    let current_is_empty = cur_map.is_empty();

    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    for path in cur_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in base_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in ours_map.keys() {
        all_paths.insert(path.as_str());
    }
    for path in theirs_map.keys() {
        all_paths.insert(path.as_str());
    }

    let mut next = Index::new();
    for path in all_paths {
        let cur = cur_map.get(path).copied();
        let cur_spec = cur.map(|e| (e.hash, e.mode));
        let o = base_map.get(path).copied();
        let a = ours_map.get(path).copied();
        let b = theirs_map.get(path).copied();

        match (o, a, b) {
            (None, None, None) => {
                if let Some(i) = cur {
                    next.add(clone_index_entry(i));
                }
            }
            (None, Some(a_spec), None) => match cur {
                Some(i) if cur_spec == Some(a_spec) => next.add(clone_index_entry(i)),
                Some(_) => {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
                None if current_is_empty => {
                    next.add(make_stage_index_entry(path.to_string(), a_spec, 0, false));
                }
                None => {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
            },
            (None, None, Some(b_spec)) => match cur {
                Some(i) if cur_spec == Some(b_spec) => next.add(clone_index_entry(i)),
                Some(_) => {
                    return Err(ReadTreeMergeError::EntryWouldBeOverwritten {
                        path: path.to_string(),
                    });
                }
                None => {
                    next.add(make_stage_index_entry(path.to_string(), b_spec, 0, false));
                }
            },
            (None, Some(a_spec), Some(b_spec)) => {
                if a_spec == b_spec {
                    match cur {
                        Some(i) if cur_spec == Some(a_spec) => next.add(clone_index_entry(i)),
                        Some(_) => {
                            return Err(ReadTreeMergeError::EntryNotUpToDate {
                                path: path.to_string(),
                            });
                        }
                        None => {
                            next.add(make_stage_index_entry(path.to_string(), a_spec, 0, false));
                        }
                    }
                } else {
                    if let Some(_) = cur
                        && cur_spec != Some(a_spec)
                    {
                        return Err(ReadTreeMergeError::EntryNotUpToDate {
                            path: path.to_string(),
                        });
                    }
                    next.add(make_stage_index_entry(path.to_string(), a_spec, 2, false));
                    next.add(make_stage_index_entry(path.to_string(), b_spec, 3, false));
                }
            }
            (Some(_), None, None) => {
                if cur.is_some() {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
            }
            (Some(o_spec), Some(a_spec), None) => {
                if let Some(_) = cur
                    && cur_spec != Some(a_spec)
                {
                    return Err(ReadTreeMergeError::EntryNotUpToDate {
                        path: path.to_string(),
                    });
                }
                next.add(make_stage_index_entry(path.to_string(), o_spec, 1, false));
                next.add(make_stage_index_entry(path.to_string(), a_spec, 2, false));
            }
            (Some(o_spec), None, Some(b_spec)) => {
                if cur.is_some() {
                    return Err(ReadTreeMergeError::EntryWouldBeOverwritten {
                        path: path.to_string(),
                    });
                }
                next.add(make_stage_index_entry(path.to_string(), o_spec, 1, false));
                next.add(make_stage_index_entry(path.to_string(), b_spec, 3, false));
            }
            (Some(o_spec), Some(a_spec), Some(b_spec)) => {
                if a_spec == b_spec {
                    if o_spec == a_spec {
                        // All three equal: preserve local index entry (or deletion) untouched.
                        if let Some(i) = cur {
                            next.add(clone_index_entry(i));
                        } else if current_is_empty {
                            next.add(make_stage_index_entry(path.to_string(), a_spec, 0, false));
                        }
                    } else {
                        match cur {
                            Some(i) if cur_spec == Some(a_spec) => next.add(clone_index_entry(i)),
                            Some(_) => {
                                return Err(ReadTreeMergeError::EntryNotUpToDate {
                                    path: path.to_string(),
                                });
                            }
                            None => {
                                next.add(make_stage_index_entry(
                                    path.to_string(),
                                    a_spec,
                                    0,
                                    false,
                                ));
                            }
                        }
                    }
                } else if o_spec == b_spec {
                    // Only ours changed.
                    match cur {
                        Some(i) if cur_spec == Some(a_spec) => next.add(clone_index_entry(i)),
                        Some(_) => {
                            return Err(ReadTreeMergeError::EntryNotUpToDate {
                                path: path.to_string(),
                            });
                        }
                        None => {
                            next.add(make_stage_index_entry(path.to_string(), a_spec, 0, false));
                        }
                    }
                } else if o_spec == a_spec {
                    // Only theirs changed: fast-forward to b_spec.
                    match cur {
                        Some(i) if cur_spec == Some(b_spec) => next.add(clone_index_entry(i)),
                        Some(i) if cur_spec == Some(a_spec) => {
                            next.add(make_stage_index_entry(
                                path.to_string(),
                                b_spec,
                                0,
                                i.flags.skip_worktree,
                            ));
                        }
                        Some(_) => {
                            return Err(ReadTreeMergeError::EntryNotUpToDate {
                                path: path.to_string(),
                            });
                        }
                        None if current_is_empty => {
                            next.add(make_stage_index_entry(path.to_string(), b_spec, 0, false));
                        }
                        None => {
                            return Err(ReadTreeMergeError::EntryNotUpToDate {
                                path: path.to_string(),
                            });
                        }
                    }
                } else {
                    // True 3-way conflict: write stages 1, 2, 3.
                    if let Some(_) = cur
                        && cur_spec != Some(a_spec)
                    {
                        return Err(ReadTreeMergeError::EntryNotUpToDate {
                            path: path.to_string(),
                        });
                    }
                    next.add(make_stage_index_entry(path.to_string(), o_spec, 1, false));
                    next.add(make_stage_index_entry(path.to_string(), a_spec, 2, false));
                    next.add(make_stage_index_entry(path.to_string(), b_spec, 3, false));
                }
            }
        }
    }

    check_stage0_path_conflicts(&next)?;
    Ok(next)
}

/// Register `dir` and all of its ancestors as (initially empty) directory keys,
/// charging each newly created intermediate directory entry against `max_entries`.
fn ensure_ancestor_dirs_bounded(
    entries_map: &mut HashMap<PathBuf, Vec<TreeItem>>,
    dir: &Path,
    total_entries: &mut usize,
    max_entries: usize,
) -> Result<(), TreePlumbingError> {
    let mut current = Some(dir);
    while let Some(path) = current {
        if path.as_os_str().is_empty() {
            break;
        }
        if entries_map.contains_key(path) {
            break;
        }
        charge_tree_build_entry(total_entries, max_entries)?;
        entries_map.insert(path.to_path_buf(), Vec::new());
        current = path.parent();
    }
    Ok(())
}

/// Register `dir` and all of its ancestors as (initially empty) directory keys.
#[cfg(test)]
fn ensure_ancestor_dirs(entries_map: &mut HashMap<PathBuf, Vec<TreeItem>>, dir: &Path) {
    let mut total = 0usize;
    let _ = ensure_ancestor_dirs_bounded(entries_map, dir, &mut total, usize::MAX);
}

/// Iteratively assemble and persist the nested tree bottom-up (deepest
/// directories first), avoiding call-stack recursion and quadratic scans.
fn build_tree_iteratively(
    entries_map: &mut HashMap<PathBuf, Vec<TreeItem>>,
    storage: &ClientStorage,
) -> Result<ObjectHash, TreePlumbingError> {
    let mut subdirs: Vec<PathBuf> = entries_map
        .keys()
        .filter(|path| !path.as_os_str().is_empty())
        .cloned()
        .collect();
    // Deepest directories first so every child subtree is finalized and inserted
    // into its parent before that parent is built.
    subdirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    for subdir in subdirs {
        let items = entries_map.remove(&subdir).unwrap_or_default();
        let subtree_id = build_and_save_tree(items, storage)?;
        let name = subdir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| TreePlumbingError::NonUtf8Path(subdir.display().to_string()))?
            .to_string();
        let parent = subdir
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        entries_map.entry(parent).or_default().push(TreeItem::new(
            TreeItemMode::Tree,
            subtree_id,
            name,
        ));
    }

    let root_items = entries_map.remove(Path::new("")).unwrap_or_default();
    build_and_save_tree(root_items, storage)
}

fn build_tree_object(mut items: Vec<TreeItem>) -> Result<Tree, TreePlumbingError> {
    sort_tree_items_for_git(&mut items);
    if items.is_empty() {
        // `Tree::from_tree_items` rejects an empty item list, but an empty
        // directory — most importantly an empty index at the root — must
        // serialize to the canonical empty tree object (`4b825dc…` for SHA-1),
        // matching `git write-tree`.
        let empty_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        Tree::from_bytes(&[], empty_id).map_err(|error| TreePlumbingError::Tree(error.to_string()))
    } else {
        Tree::from_tree_items(items).map_err(|error| TreePlumbingError::Tree(error.to_string()))
    }
}

fn build_and_save_tree(
    items: Vec<TreeItem>,
    storage: &ClientStorage,
) -> Result<ObjectHash, TreePlumbingError> {
    let tree = build_tree_object(items)?;
    save_tree_object(&tree, storage)?;
    Ok(tree.id)
}

/// Persist a tree object to the local object store.
fn save_tree_object(tree: &Tree, storage: &ClientStorage) -> Result<(), TreePlumbingError> {
    let data = tree
        .to_data()
        .map_err(|error| TreePlumbingError::Tree(error.to_string()))?;
    storage
        .put(&tree.id, &data, tree.get_type())
        .map_err(|error| TreePlumbingError::Storage(error.to_string()))?;
    Ok(())
}

/// Iterative depth-first flatten of a tree's leaf entries into `(path, item)`
/// pairs using a caller-supplied [`TreeObjectReader`], with explicit depth,
/// entry-count, and ancestor-path cycle protection.
pub fn collect_tree_leaves_with_reader<R: TreeObjectReader>(
    tree_id: &ObjectHash,
    prefix: &str,
    reader: &R,
    out: &mut Vec<(String, TreeItem)>,
) -> Result<(), TreePlumbingError> {
    collect_tree_leaves_with_limits(
        tree_id,
        prefix,
        reader,
        MAX_TREE_DEPTH,
        MAX_TREE_ENTRIES,
        out,
    )
}

/// Flatten a tree's leaf entries from a [`ClientStorage`] object store.
pub fn collect_tree_leaves(
    tree_id: &ObjectHash,
    prefix: &str,
    storage: &ClientStorage,
    out: &mut Vec<(String, TreeItem)>,
) -> Result<(), TreePlumbingError> {
    collect_tree_leaves_with_reader(tree_id, prefix, storage, out)
}

fn collect_tree_leaves_with_limits<R: TreeObjectReader>(
    root_tree_id: &ObjectHash,
    root_prefix: &str,
    reader: &R,
    max_depth: usize,
    max_entries: usize,
    out: &mut Vec<(String, TreeItem)>,
) -> Result<(), TreePlumbingError> {
    struct WalkFrame {
        tree_id: ObjectHash,
        prefix: String,
        items: Vec<TreeItem>,
        next_idx: usize,
    }

    let load_tree = |id: &ObjectHash, path: &str| -> Result<Tree, TreePlumbingError> {
        let (data, obj_type) = reader
            .get_tree_object(id)
            .map_err(|error| TreePlumbingError::Storage(error.to_string()))?;
        if obj_type != ObjectType::Tree {
            return Err(TreePlumbingError::WrongObjectType {
                path: path.to_string(),
                object: *id,
                expected: ObjectType::Tree,
                actual: obj_type,
            });
        }
        Tree::from_bytes(&data, *id).map_err(|error| TreePlumbingError::Tree(error.to_string()))
    };

    let root_tree = load_tree(root_tree_id, root_prefix)?;
    // Track only the active ancestor path along the DFS stack so legitimate
    // DAG reuse across sibling subtrees succeeds while any cycle A -> ... -> A
    // fails immediately.
    let mut active_ancestors: HashSet<ObjectHash> = HashSet::new();
    active_ancestors.insert(*root_tree_id);

    let mut stack: Vec<WalkFrame> = vec![WalkFrame {
        tree_id: *root_tree_id,
        prefix: root_prefix.to_string(),
        items: root_tree.tree_items,
        next_idx: 0,
    }];
    let mut visited_entries: usize = 0;

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx >= frame.items.len() {
            if let Some(finished) = stack.pop() {
                active_ancestors.remove(&finished.tree_id);
            }
            continue;
        }

        let item = frame.items[frame.next_idx].clone();
        frame.next_idx += 1;

        visited_entries = visited_entries.saturating_add(1);
        if visited_entries > max_entries {
            return Err(TreePlumbingError::Tree(format!(
                "tree expansion exceeded maximum entry limit ({max_entries})"
            )));
        }

        let path = if frame.prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{}/{}", frame.prefix, item.name)
        };

        if item.mode == TreeItemMode::Tree {
            let next_depth = stack.len();
            if next_depth > max_depth {
                return Err(TreePlumbingError::Tree(format!(
                    "tree nesting depth at '{path}' exceeds maximum allowed depth ({max_depth})"
                )));
            }
            if !active_ancestors.insert(item.id) {
                return Err(TreePlumbingError::Tree(format!(
                    "cycle detected in tree object {} at '{path}'",
                    item.id
                )));
            }
            let subtree = load_tree(&item.id, &path)?;
            stack.push(WalkFrame {
                tree_id: item.id,
                prefix: path,
                items: subtree.tree_items,
                next_idx: 0,
            });
        } else {
            out.push((path, item));
        }
    }

    Ok(())
}

/// Map an index entry's stat mode to a tree-item mode. The executable bit is
/// detected via the `0o111` mask, matching Git.
fn index_mode_to_tree_mode(mode: u32, path: &str) -> Result<TreeItemMode, TreePlumbingError> {
    match mode & 0o170000 {
        0o100000 => Ok(if mode & 0o111 != 0 {
            TreeItemMode::BlobExecutable
        } else {
            TreeItemMode::Blob
        }),
        0o120000 => Ok(TreeItemMode::Link),
        0o040000 => Ok(TreeItemMode::Tree),
        0o160000 => Ok(TreeItemMode::Commit),
        _ => Err(TreePlumbingError::UnsupportedMode {
            path: path.to_string(),
            mode,
        }),
    }
}

/// Map a tree-item mode back to the canonical index stat mode.
fn tree_mode_to_index_mode(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the public contract: the signatures `write-tree` / `read-tree` and
    /// the merge/cherry-pick callers depend on must not drift silently.
    #[test]
    fn public_api_signatures_are_frozen() {
        let _write: fn(&Index) -> Result<ObjectHash, TreePlumbingError> = write_tree_from_index;
        let _validate: fn(&Index) -> Result<(), TreePlumbingError> = validate_index_objects;
        let _read: fn(&ObjectHash) -> Result<Index, TreePlumbingError> = read_tree_into_index;
    }

    #[test]
    fn index_mode_mapping_round_trips() {
        for (index_mode, tree_mode) in [
            (0o100644u32, TreeItemMode::Blob),
            (0o100755, TreeItemMode::BlobExecutable),
            (0o120000, TreeItemMode::Link),
            (0o160000, TreeItemMode::Commit),
        ] {
            let mapped = index_mode_to_tree_mode(index_mode, "p").expect("supported mode");
            assert_eq!(mapped, tree_mode, "index {index_mode:o} -> tree mode");
            assert_eq!(
                tree_mode_to_index_mode(tree_mode),
                index_mode,
                "tree mode -> index {index_mode:o}"
            );
        }
    }

    #[test]
    fn executable_bit_detected_via_mask() {
        assert_eq!(
            index_mode_to_tree_mode(0o100750, "p").unwrap(),
            TreeItemMode::BlobExecutable
        );
        assert_eq!(
            index_mode_to_tree_mode(0o100644, "p").unwrap(),
            TreeItemMode::Blob
        );
    }

    #[test]
    fn unsupported_file_mode_is_rejected() {
        let error = index_mode_to_tree_mode(0o010000, "fifo").unwrap_err();
        assert!(matches!(error, TreePlumbingError::UnsupportedMode { .. }));
    }

    /// The builder must register intermediate directories so a deeply-nested
    /// path with no sibling files is not dropped — the bug in the earlier
    /// per-command builders.
    #[test]
    fn ensure_ancestor_dirs_registers_every_level() {
        let mut map: HashMap<PathBuf, Vec<TreeItem>> = HashMap::new();
        ensure_ancestor_dirs(&mut map, Path::new("a/b"));
        assert!(
            map.contains_key(Path::new("a")),
            "intermediate 'a' registered"
        );
        assert!(map.contains_key(Path::new("a/b")), "'a/b' registered");
        assert!(
            !map.contains_key(Path::new("")),
            "root is not a directory key"
        );
    }

    #[test]
    fn normalize_read_tree_prefix_valid_and_invalid() {
        assert_eq!(normalize_read_tree_prefix("sub/").unwrap(), "sub");
        assert_eq!(normalize_read_tree_prefix("sub").unwrap(), "sub");
        assert_eq!(normalize_read_tree_prefix("a/b/c/").unwrap(), "a/b/c");
        assert_eq!(normalize_read_tree_prefix("").unwrap(), "");

        for bad in [
            "/absolute",
            "/",
            "../escape",
            "a/../b",
            "./sub",
            "a//b",
            ".libra/sub",
            ".git/sub",
            "sub\\win",
        ] {
            assert!(
                normalize_read_tree_prefix(bad).is_err(),
                "prefix '{bad}' must be rejected"
            );
        }
    }

    struct InMemoryTreeReader {
        objects: HashMap<ObjectHash, (Vec<u8>, ObjectType)>,
    }

    impl InMemoryTreeReader {
        fn new() -> Self {
            Self {
                objects: HashMap::new(),
            }
        }

        fn insert_tree(&mut self, items: Vec<TreeItem>) -> ObjectHash {
            let tree = Tree::from_tree_items(items).expect("valid tree items");
            let data = tree.to_data().expect("serialize tree");
            let id = tree.id;
            self.objects.insert(id, (data, ObjectType::Tree));
            id
        }

        fn insert_raw_tree(&mut self, id: ObjectHash, items: Vec<TreeItem>) {
            let tree = Tree::from_tree_items(items).expect("valid tree items");
            let data = tree.to_data().expect("serialize tree");
            self.objects.insert(id, (data, ObjectType::Tree));
        }

        fn insert_blob(&mut self, body: &[u8]) -> ObjectHash {
            let id = ObjectHash::from_type_and_data(ObjectType::Blob, body);
            self.objects.insert(id, (body.to_vec(), ObjectType::Blob));
            id
        }
    }

    impl TreeObjectReader for InMemoryTreeReader {
        fn get_tree_object(
            &self,
            object_id: &ObjectHash,
        ) -> Result<(Vec<u8>, ObjectType), GitError> {
            self.objects
                .get(object_id)
                .cloned()
                .ok_or_else(|| GitError::ObjectNotFound(object_id.to_string()))
        }
    }

    #[test]
    fn shared_dag_subtrees_expand_cleanly_across_siblings() {
        let mut reader = InMemoryTreeReader::new();
        let blob_a = reader.insert_blob(b"alpha\n");
        let blob_b = reader.insert_blob(b"beta\n");

        let shared_leaf = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, blob_a, "a.txt".to_string()),
            TreeItem::new(TreeItemMode::BlobExecutable, blob_b, "b.sh".to_string()),
        ]);
        let root = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Tree, shared_leaf, "left".to_string()),
            TreeItem::new(TreeItemMode::Tree, shared_leaf, "right".to_string()),
        ]);

        let index = read_tree_into_index_with_reader(&root, &reader)
            .expect("valid DAG reuse across sibling subtrees must succeed");
        let mut paths: Vec<String> = index
            .tracked_entries(0)
            .into_iter()
            .map(|e| e.name.clone())
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            vec!["left/a.txt", "left/b.sh", "right/a.txt", "right/b.sh"]
        );
        assert_eq!(index.get("left/a.txt", 0).unwrap().hash, blob_a);
        assert_eq!(index.get("right/b.sh", 0).unwrap().mode, 0o100755);
    }

    #[test]
    fn cyclic_tree_a_to_b_to_a_and_self_cycle_return_error() {
        let mut reader = InMemoryTreeReader::new();
        let id_a = ObjectHash::from_type_and_data(ObjectType::Tree, b"synthetic-cycle-a");
        let id_b = ObjectHash::from_type_and_data(ObjectType::Tree, b"synthetic-cycle-b");
        reader.insert_raw_tree(
            id_a,
            vec![TreeItem::new(TreeItemMode::Tree, id_b, "b".to_string())],
        );
        reader.insert_raw_tree(
            id_b,
            vec![TreeItem::new(TreeItemMode::Tree, id_a, "a".to_string())],
        );

        let err = read_tree_into_index_with_reader(&id_a, &reader)
            .err()
            .expect("cyclic tree A -> B -> A must return an error");
        assert!(
            matches!(err, TreePlumbingError::Tree(ref msg) if msg.contains("cycle")),
            "expected cycle error, got: {err:?}"
        );

        // Direct self-cycle A -> A must also return an error immediately.
        let id_self = ObjectHash::from_type_and_data(ObjectType::Tree, b"synthetic-self-cycle");
        reader.insert_raw_tree(
            id_self,
            vec![TreeItem::new(
                TreeItemMode::Tree,
                id_self,
                "loop".to_string(),
            )],
        );
        let self_err = read_tree_into_index_with_reader(&id_self, &reader)
            .err()
            .expect("self-cyclic tree must return an error");
        assert!(
            matches!(self_err, TreePlumbingError::Tree(ref msg) if msg.contains("cycle")),
            "expected cycle error, got: {self_err:?}"
        );
    }

    #[test]
    fn over_deep_tree_exceeding_max_depth_fails_without_stack_overflow() {
        let mut reader = InMemoryTreeReader::new();
        let leaf_blob = reader.insert_blob(b"deep\n");
        let mut current = reader.insert_tree(vec![TreeItem::new(
            TreeItemMode::Blob,
            leaf_blob,
            "leaf.txt".to_string(),
        )]);

        // Build a chain of MAX_TREE_DEPTH + 2 nested trees (4098 levels deep).
        for i in 0..=(MAX_TREE_DEPTH + 1) {
            current = reader.insert_tree(vec![TreeItem::new(
                TreeItemMode::Tree,
                current,
                format!("d{i}"),
            )]);
        }

        let err = read_tree_into_index_with_reader(&current, &reader)
            .err()
            .expect("over-deep tree must return depth limit error");
        assert!(
            matches!(err, TreePlumbingError::Tree(ref msg) if msg.contains("depth")),
            "expected depth limit error, got: {err:?}"
        );
    }

    #[test]
    fn dag_entry_explosion_is_capped_by_max_entries() {
        let mut reader = InMemoryTreeReader::new();
        let blob = reader.insert_blob(b"x");
        let mut current = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, blob, "0".to_string()),
            TreeItem::new(TreeItemMode::Blob, blob, "1".to_string()),
        ]);
        // Binary diamond DAG of depth 10 => 2^11 = 2048 leaves; test custom low cap cleanly.
        for _ in 0..10 {
            current = reader.insert_tree(vec![
                TreeItem::new(TreeItemMode::Tree, current, "l".to_string()),
                TreeItem::new(TreeItemMode::Tree, current, "r".to_string()),
            ]);
        }

        let mut out = Vec::new();
        let err =
            collect_tree_leaves_with_limits(&current, "", &reader, MAX_TREE_DEPTH, 256, &mut out)
                .expect_err("DAG exceeding max_entries must fail");
        assert!(
            matches!(err, TreePlumbingError::Tree(ref msg) if msg.contains("entry limit")),
            "expected entry limit error, got: {err:?}"
        );
    }

    #[test]
    fn mistyped_subtree_object_returns_wrong_object_type() {
        let mut reader = InMemoryTreeReader::new();
        let blob = reader.insert_blob(b"not a tree");
        let root = reader.insert_tree(vec![TreeItem::new(
            TreeItemMode::Tree,
            blob,
            "bogus_dir".to_string(),
        )]);

        let err = read_tree_into_index_with_reader(&root, &reader)
            .err()
            .expect("blob referenced as subtree must fail");
        assert!(
            matches!(
                err,
                TreePlumbingError::WrongObjectType {
                    expected: ObjectType::Tree,
                    actual: ObjectType::Blob,
                    ..
                }
            ),
            "expected WrongObjectType, got: {err:?}"
        );
    }

    #[test]
    fn write_tree_from_leaves_with_limits_rejects_excess_entries_before_persisting() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp = tempfile::tempdir().expect("create temp object dir");
        let objects_dir = temp.path().join("objects");
        let storage =
            ClientStorage::try_init_local(objects_dir.clone()).expect("init local storage");
        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, b"payload");
        storage
            .put(&blob_id, b"payload", ObjectType::Blob)
            .expect("write fixture blob");

        // 2 leaves + 5 generated intermediate directories (`a`, `a/b`, `a/b/c`,
        // `x`, `x/y`) = 7 total tree entries.
        let leaves = vec![
            (PathBuf::from("a/b/c/f1.txt"), TreeItemMode::Blob, blob_id),
            (PathBuf::from("x/y/f2.txt"), TreeItemMode::Blob, blob_id),
        ];

        // Cap of 6 must fail BEFORE opening storage or persisting any tree object.
        let opened = AtomicBool::new(false);
        let err = write_tree_from_leaves_with_storage_and_limits(
            leaves.clone(),
            MAX_TREE_DEPTH,
            6,
            || {
                opened.store(true, Ordering::SeqCst);
                ClientStorage::try_init_local(objects_dir.clone()).map_err(TreePlumbingError::from)
            },
        )
        .expect_err("leaves + generated parent dirs exceeding max_entries must fail");
        assert!(
            matches!(err, TreePlumbingError::Tree(ref msg) if msg.contains("maximum entry count")),
            "expected maximum entry count error, got: {err:?}"
        );
        assert!(
            !opened.load(Ordering::SeqCst),
            "storage must not even be opened when entry cap is exceeded"
        );

        // Verify the public `write_tree_from_leaves_with_limits` also fails closed
        // before touching any repository/storage state.
        let pub_err = write_tree_from_leaves_with_limits(leaves.clone(), MAX_TREE_DEPTH, 6)
            .expect_err("public write_tree_from_leaves_with_limits must enforce entry cap");
        assert!(
            matches!(pub_err, TreePlumbingError::Tree(ref msg) if msg.contains("maximum entry count")),
            "expected maximum entry count error, got: {pub_err:?}"
        );

        // Count loose object files: only the 1 fixture blob should exist (zero trees persisted).
        let count_loose_objects = |dir: &Path| -> usize {
            let mut count = 0usize;
            for entry in std::fs::read_dir(dir).expect("read objects dir").flatten() {
                if entry.path().is_dir()
                    && entry.file_name().len() == 2
                    && let Ok(sub) = std::fs::read_dir(entry.path())
                {
                    count += sub.flatten().filter(|e| e.path().is_file()).count();
                }
            }
            count
        };
        assert_eq!(
            count_loose_objects(&objects_dir),
            1,
            "zero tree objects may be persisted when entry cap fails"
        );

        // Exact cap of 7 must succeed and persist all 6 tree objects (root + 5 subdirs).
        let root_id =
            write_tree_from_leaves_with_storage_and_limits(leaves, MAX_TREE_DEPTH, 7, || {
                ClientStorage::try_init_local(objects_dir.clone()).map_err(TreePlumbingError::from)
            })
            .expect("exact cap of 7 entries must succeed");
        assert!(storage.exist(&root_id), "persisted root tree must exist");
        assert_eq!(
            count_loose_objects(&objects_dir),
            7,
            "expected 1 blob + 6 tree objects after successful build"
        );
    }

    fn setup_rl10_temp_repo_with_index() -> (
        tempfile::TempDir,
        PathBuf,
        ClientStorage,
        crate::internal::worktree_scope::ScopeOverrideGuard,
        Index,
    ) {
        let temp = tempfile::tempdir().expect("create rl10 tempdir");
        let libra_dir = temp.path().join(".libra");
        let objects_dir = libra_dir.join("objects");
        std::fs::create_dir_all(&objects_dir).expect("mkdir .libra/objects");
        let db_path = libra_dir.join("libra.db");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime")
            .block_on(crate::internal::db::create_database(
                &db_path.to_string_lossy(),
            ))
            .expect("create temporary libra.db");
        let storage =
            ClientStorage::try_init_local(objects_dir.clone()).expect("init local storage");
        let guard = crate::internal::worktree_scope::WorktreeScope::override_scope(
            temp.path().to_path_buf(),
        );

        let blob1 = ObjectHash::from_type_and_data(ObjectType::Blob, b"content1\n");
        let blob2 = ObjectHash::from_type_and_data(ObjectType::Blob, b"content2\n");
        let empty_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"");
        storage
            .put(&blob1, b"content1\n", ObjectType::Blob)
            .expect("put blob1");
        storage
            .put(&blob2, b"content2\n", ObjectType::Blob)
            .expect("put blob2");
        storage
            .put(&empty_blob, b"", ObjectType::Blob)
            .expect("put empty_blob");

        let mut index = Index::new();
        let mut e1 = IndexEntry::new_from_blob("wanted_file".to_string(), blob1, 9);
        e1.mode = 0o100644;
        index.add(e1);
        let mut e2 = IndexEntry::new_from_blob("unwanted_file".to_string(), blob2, 9);
        e2.mode = 0o100644;
        index.add(e2);
        let mut e3 = IndexEntry::new_from_blob("foo/file".to_string(), empty_blob, 0);
        e3.mode = 0o100644;
        index.add(e3);

        (temp, objects_dir, storage, guard, index)
    }

    fn collect_object_files(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut files = std::collections::BTreeSet::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&cur) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    files.insert(p);
                }
            }
        }
        files
    }

    #[test]
    fn rl10_compute_matches_write() {
        let (_temp, _objects_dir, _storage, _guard, index) = setup_rl10_temp_repo_with_index();
        let computed = compute_tree_ids_from_index(&index).expect("compute tree ids");
        let written_root = write_tree_from_index(&index).expect("write tree from index");
        let computed_root = computed
            .iter()
            .find(|tree| tree.path.is_empty())
            .expect("computed root entry");
        assert_eq!(computed_root.id, written_root);
    }

    #[test]
    fn rl10_compute_writes_nothing() {
        let (_temp, objects_dir, storage, _guard, mut index) = setup_rl10_temp_repo_with_index();
        let new_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"x\n");
        storage
            .put(&new_blob, b"x\n", ObjectType::Blob)
            .expect("put new_blob");
        let mut new_entry = IndexEntry::new_from_blob("newf".to_string(), new_blob, 2);
        new_entry.mode = 0o100644;
        index.add(new_entry);

        let before = collect_object_files(&objects_dir);
        let _computed = compute_tree_ids_from_index(&index).expect("compute tree ids");
        let after = collect_object_files(&objects_dir);
        assert_eq!(before, after);
    }

    #[test]
    fn rl10_compute_missing_tree_stays_absent() {
        let (_temp, _objects_dir, storage, _guard, mut index) = setup_rl10_temp_repo_with_index();
        let new_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"x\n");
        storage
            .put(&new_blob, b"x\n", ObjectType::Blob)
            .expect("put new_blob");
        let mut new_entry = IndexEntry::new_from_blob("newf".to_string(), new_blob, 2);
        new_entry.mode = 0o100644;
        index.add(new_entry);

        let computed = compute_tree_ids_from_index(&index).expect("compute tree ids");
        let root = computed
            .iter()
            .find(|tree| tree.path.is_empty())
            .expect("root tree");
        assert!(!storage.exist(&root.id));
    }

    #[test]
    fn rl10_compute_marks_unclean_root() {
        let (_temp, _objects_dir, _storage, _guard, mut index) = setup_rl10_temp_repo_with_index();
        let empty_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"");
        let mut ita = IndexEntry::new_from_blob("foo/new".to_string(), empty_blob, 0);
        ita.mode = 0o100644;
        ita.flags.intent_to_add = true;
        index.add(ita);

        let computed = compute_tree_ids_from_index(&index).expect("compute tree ids");
        let root = computed
            .iter()
            .find(|tree| tree.path.is_empty())
            .expect("root tree");
        assert!(root.has_unclean_descendant);
    }

    #[test]
    fn rl10_compute_marks_unclean_subdir() {
        let (_temp, _objects_dir, _storage, _guard, mut index) = setup_rl10_temp_repo_with_index();
        let empty_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"");
        let mut ita = IndexEntry::new_from_blob("foo/new".to_string(), empty_blob, 0);
        ita.mode = 0o100644;
        ita.flags.intent_to_add = true;
        index.add(ita);

        let computed = compute_tree_ids_from_index(&index).expect("compute tree ids");
        let foo = computed
            .iter()
            .find(|tree| tree.path == "foo")
            .expect("foo subtree");
        assert!(foo.has_unclean_descendant);
    }

    #[test]
    fn mc25_compute_tree_id_matches_write_and_skips_intent_to_add() {
        let (_temp, objects_dir, storage, _guard, mut index) = setup_rl10_temp_repo_with_index();
        let empty_blob = ObjectHash::from_type_and_data(ObjectType::Blob, b"");
        let mut ita = IndexEntry::new_from_blob("intent_only.txt".to_string(), empty_blob, 0);
        ita.mode = 0o100644;
        ita.flags.intent_to_add = true;
        index.add(ita);

        let before = collect_object_files(&objects_dir);
        let computed_root = compute_tree_id_from_index(&index).expect("compute root tree id");
        let after = collect_object_files(&objects_dir);
        assert_eq!(before, after, "compute_tree_id_from_index wrote objects");
        assert!(!storage.exist(&computed_root));

        let written_root = write_tree_from_index(&index).expect("write tree from index");
        assert_eq!(computed_root, written_root);
    }

    #[test]
    fn mc25_compute_tree_id_empty_index() {
        let index = Index::new();
        let computed = compute_tree_id_from_index(&index).expect("empty tree id");
        let expected = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        assert_eq!(computed, expected);
    }

    #[test]
    fn plm07_twoway_merge_rules_and_rejections() {
        let mut reader = InMemoryTreeReader::new();
        let b1 = reader.insert_blob(b"v1\n");
        let b2 = reader.insert_blob(b"v2\n");
        let b_local = reader.insert_blob(b"local\n");
        let b_added = reader.insert_blob(b"added\n");

        let old_tree = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, b1, "ff.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b1, "keep_staged.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b1, "staged_del.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b1, "removed.txt".to_string()),
        ]);
        let new_tree = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, b2, "ff.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b1, "keep_staged.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b1, "staged_del.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, b_added, "new.txt".to_string()),
        ]);

        let mut cur = Index::new();
        let mut add_entry = |name: &str, hash: ObjectHash| {
            let mut e = IndexEntry::new_from_blob(name.to_string(), hash, 0);
            e.mode = 0o100644;
            cur.add(e);
        };
        add_entry("ff.txt", b1);
        add_entry("keep_staged.txt", b_local);
        add_entry("removed.txt", b1);
        add_entry("local_only.txt", b_local);

        let merged = twoway_merge_trees_into_index_with_reader(&old_tree, &new_tree, &cur, &reader)
            .expect("clean two-way merge");
        assert_eq!(merged.get("ff.txt", 0).map(|e| e.hash), Some(b2));
        assert_eq!(
            merged.get("keep_staged.txt", 0).map(|e| e.hash),
            Some(b_local)
        );
        assert!(merged.get("staged_del.txt", 0).is_none());
        assert!(merged.get("removed.txt", 0).is_none());
        assert_eq!(
            merged.get("local_only.txt", 0).map(|e| e.hash),
            Some(b_local)
        );
        assert_eq!(merged.get("new.txt", 0).map(|e| e.hash), Some(b_added));

        // Conflicting local modification on ff.txt must fail closed with EntryNotUpToDate.
        let mut dirty = cur;
        let mut bad = IndexEntry::new_from_blob("ff.txt".to_string(), b_local, 0);
        bad.mode = 0o100644;
        dirty.add(bad);
        let err = match twoway_merge_trees_into_index_with_reader(
            &old_tree, &new_tree, &dirty, &reader,
        ) {
            Ok(_) => panic!("conflicting local staged edit must fail"),
            Err(err) => err,
        };
        assert!(matches!(
            err,
            ReadTreeMergeError::EntryNotUpToDate { ref path } if path == "ff.txt"
        ));
    }

    #[test]
    fn plm07_threeway_merge_stages_and_non_aggressive_deletes() {
        let mut reader = InMemoryTreeReader::new();
        let base_b = reader.insert_blob(b"base\n");
        let ours_b = reader.insert_blob(b"ours\n");
        let theirs_b = reader.insert_blob(b"theirs\n");

        let base_tree = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, base_b, "conflict.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "ff_theirs.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "del_theirs.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "del_ours.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "del_both.txt".to_string()),
        ]);
        let ours_tree = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, ours_b, "conflict.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "ff_theirs.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "del_theirs.txt".to_string()),
        ]);
        let theirs_tree = reader.insert_tree(vec![
            TreeItem::new(TreeItemMode::Blob, theirs_b, "conflict.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, theirs_b, "ff_theirs.txt".to_string()),
            TreeItem::new(TreeItemMode::Blob, base_b, "del_ours.txt".to_string()),
        ]);

        let current = read_tree_into_index_with_reader(&ours_tree, &reader).expect("ours index");
        let merged = threeway_merge_trees_into_index_with_reader(
            &base_tree,
            &ours_tree,
            &theirs_tree,
            &current,
            &reader,
        )
        .expect("three-way merge");

        assert_eq!(
            merged.get("ff_theirs.txt", 0).map(|e| e.hash),
            Some(theirs_b)
        );
        assert!(merged.get("del_both.txt", 0).is_none());
        assert_eq!(merged.get("conflict.txt", 1).map(|e| e.hash), Some(base_b));
        assert_eq!(merged.get("conflict.txt", 2).map(|e| e.hash), Some(ours_b));
        assert_eq!(
            merged.get("conflict.txt", 3).map(|e| e.hash),
            Some(theirs_b)
        );
        // Non-aggressive Git 3-way merge leaves one-sided deletes as unmerged stages 1+2 / 1+3.
        assert_eq!(
            merged.get("del_theirs.txt", 1).map(|e| e.hash),
            Some(base_b)
        );
        assert_eq!(
            merged.get("del_theirs.txt", 2).map(|e| e.hash),
            Some(base_b)
        );
        assert!(merged.get("del_theirs.txt", 3).is_none());
        assert_eq!(merged.get("del_ours.txt", 1).map(|e| e.hash), Some(base_b));
        assert!(merged.get("del_ours.txt", 2).is_none());
        assert_eq!(merged.get("del_ours.txt", 3).map(|e| e.hash), Some(base_b));
    }
}
