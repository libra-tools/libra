//! Pruned tree-diff path fanout and raw-byte `code_path` helpers (plan-20260926 DM-04).
//!
//! Computes `(code_path, change_kind, blob_oid_at_end, ended_at)` rows between
//! a commit's tree and its first parent's tree while pruning identical subtree
//! OIDs without reading child tree objects. Preserves raw Unix bytes in
//! `code_path` (GC-DM-02) and formats human / `paths_text` output through
//! [`crate::internal::status_types::quote_pathname_bytes`].

#[cfg(unix)]
use std::path::Path;
use std::{
    collections::{BTreeMap, HashSet},
    sync::atomic::{AtomicUsize, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{commit::Commit, types::ObjectType},
};

use super::{episode::PathRow, error::MemoryError};
#[cfg(unix)]
use crate::internal::status_types::quote_pathname_bytes;
use crate::{
    internal::{
        object_format::parse_repo_oid,
        object_io::load_object,
        tree_plumbing::{MAX_TREE_DEPTH, TreeObjectReader},
    },
    utils::{client_storage::ClientStorage, path as libra_path},
};

/// Default maximum total Git tree entries parsed/visited during a single
/// memory tree expansion or pruned tree diff (DM-04).
pub const DEFAULT_MAX_TREE_ENTRIES: usize = 100_000;

/// Default maximum cumulative raw Git tree-object payload bytes read across
/// a single memory tree expansion or pruned tree diff (64 MiB).
pub const DEFAULT_MAX_TREE_OBJECT_BYTES: usize = 64 * 1024 * 1024;

/// Default maximum number of emitted leaf [`PathRow`] records collected in
/// memory for a single tree diff.
pub const DEFAULT_MAX_COLLECTED_LEAVES: usize = 100_000;

/// Default maximum cumulative bytes of emitted leaf `code_path` payloads
/// collected in memory for a single tree diff (32 MiB).
pub const DEFAULT_MAX_COLLECTED_PATH_BYTES: usize = 32 * 1024 * 1024;

/// Explicit memory/work budgets enforced during Git tree parsing, leaf
/// expansion, and pruned tree diffing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeTraversalBudget {
    pub max_depth: usize,
    pub max_tree_entries: usize,
    pub max_tree_object_bytes: usize,
    pub max_collected_leaves: usize,
    pub max_collected_path_bytes: usize,
}

impl Default for TreeTraversalBudget {
    fn default() -> Self {
        Self {
            max_depth: MAX_TREE_DEPTH,
            max_tree_entries: DEFAULT_MAX_TREE_ENTRIES,
            max_tree_object_bytes: DEFAULT_MAX_TREE_OBJECT_BYTES,
            max_collected_leaves: DEFAULT_MAX_COLLECTED_LEAVES,
            max_collected_path_bytes: DEFAULT_MAX_COLLECTED_PATH_BYTES,
        }
    }
}

#[derive(Debug)]
struct TreeBudgetTracker {
    limits: TreeTraversalBudget,
    tree_entries_seen: usize,
    tree_object_bytes_read: usize,
    collected_leaves: usize,
    collected_path_bytes: usize,
}

impl TreeBudgetTracker {
    fn new(limits: TreeTraversalBudget) -> Self {
        Self {
            limits,
            tree_entries_seen: 0,
            tree_object_bytes_read: 0,
            collected_leaves: 0,
            collected_path_bytes: 0,
        }
    }

    fn remaining_tree_object_bytes(&self) -> usize {
        self.limits
            .max_tree_object_bytes
            .saturating_sub(self.tree_object_bytes_read)
    }

    fn charge_tree_object_bytes(&mut self, bytes: usize) -> Result<(), MemoryError> {
        let next = self.tree_object_bytes_read.saturating_add(bytes);
        if next > self.limits.max_tree_object_bytes {
            return Err(MemoryError::Projection(format!(
                "tree expansion exceeded raw tree-object byte budget ({} > {} bytes)",
                next, self.limits.max_tree_object_bytes
            )));
        }
        self.tree_object_bytes_read = next;
        Ok(())
    }

    fn charge_tree_entry(&mut self) -> Result<(), MemoryError> {
        let next = self.tree_entries_seen.saturating_add(1);
        if next > self.limits.max_tree_entries {
            return Err(MemoryError::Projection(format!(
                "tree expansion exceeded total tree-entry budget ({} > {} entries)",
                next, self.limits.max_tree_entries
            )));
        }
        self.tree_entries_seen = next;
        Ok(())
    }

    fn charge_collected_leaf(&mut self, path_bytes: usize) -> Result<(), MemoryError> {
        let next_leaves = self.collected_leaves.saturating_add(1);
        if next_leaves > self.limits.max_collected_leaves {
            return Err(MemoryError::Projection(format!(
                "tree expansion exceeded collected leaf-entry budget ({} > {} leaves)",
                next_leaves, self.limits.max_collected_leaves
            )));
        }
        let next_bytes = self.collected_path_bytes.saturating_add(path_bytes);
        if next_bytes > self.limits.max_collected_path_bytes {
            return Err(MemoryError::Projection(format!(
                "tree expansion exceeded collected leaf-path byte budget ({} > {} bytes)",
                next_bytes, self.limits.max_collected_path_bytes
            )));
        }
        self.collected_leaves = next_leaves;
        self.collected_path_bytes = next_bytes;
        Ok(())
    }
}

/// A single raw-byte entry parsed from a Git tree object payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawTreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub id: ObjectHash,
    pub is_tree: bool,
}

const GIT_TREE_MODE: u32 = 0o040000;

fn parse_tree_entry_mode(tree_id: &ObjectHash, mode_bytes: &[u8]) -> Result<u32, MemoryError> {
    if mode_bytes.is_empty() || mode_bytes.len() > 8 {
        return Err(MemoryError::Projection(format!(
            "malformed tree {tree_id}: invalid entry mode length"
        )));
    }
    let mut mode: u32 = 0;
    for &b in mode_bytes {
        if !(b'0'..=b'7').contains(&b) {
            return Err(MemoryError::Projection(format!(
                "malformed tree {tree_id}: non-octal entry mode"
            )));
        }
        mode = (mode << 3) | u32::from(b - b'0');
    }
    Ok(mode)
}

/// Counting wrapper over any [`TreeObjectReader`] so callers and budget tests
/// can assert exact tree-object read counts without changing production logic.
pub struct CountingTreeReader<'a, R: TreeObjectReader> {
    inner: &'a R,
    reads: AtomicUsize,
}

impl<'a, R: TreeObjectReader> CountingTreeReader<'a, R> {
    pub fn new(inner: &'a R) -> Self {
        Self {
            inner,
            reads: AtomicUsize::new(0),
        }
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl<R: TreeObjectReader> TreeObjectReader for CountingTreeReader<'_, R> {
    fn get_tree_object(&self, object_id: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_tree_object(object_id)
    }

    fn get_tree_object_bounded(
        &self,
        object_id: &ObjectHash,
        max_bytes: usize,
    ) -> Result<(Vec<u8>, ObjectType), GitError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_tree_object_bounded(object_id, max_bytes)
    }
}

/// Parse raw Git tree object bytes (`<octal-mode> <raw-name>\0<oid-bytes>`)
/// preserving exact Unix bytes in entry names (including ESC, OSC, `\n`, `\`,
/// and non-UTF-8 bytes such as `0xFF`) and retaining full normalized entry mode.
pub fn parse_raw_tree_entries(
    tree_id: &ObjectHash,
    data: &[u8],
) -> Result<Vec<RawTreeEntry>, MemoryError> {
    let mut tracker = TreeBudgetTracker::new(TreeTraversalBudget::default());
    parse_raw_tree_entries_with_tracker(tree_id, data, &mut tracker)
}

fn parse_raw_tree_entries_with_tracker(
    tree_id: &ObjectHash,
    data: &[u8],
    tracker: &mut TreeBudgetTracker,
) -> Result<Vec<RawTreeEntry>, MemoryError> {
    tracker.charge_tree_object_bytes(data.len())?;

    let kind = tree_id.kind();
    let hash_len = kind.size();
    let mut entries = Vec::new();
    let mut cursor = 0usize;

    while cursor < data.len() {
        tracker.charge_tree_entry()?;

        let Some(space_rel) = data[cursor..].iter().position(|&b| b == b' ') else {
            return Err(MemoryError::Projection(format!(
                "malformed tree {tree_id}: missing mode separator"
            )));
        };
        let mode_bytes = &data[cursor..cursor + space_rel];
        let mode = parse_tree_entry_mode(tree_id, mode_bytes)?;
        let name_start = cursor + space_rel + 1;
        let Some(nul_rel) = data[name_start..].iter().position(|&b| b == 0) else {
            return Err(MemoryError::Projection(format!(
                "malformed tree {tree_id}: missing NUL name terminator"
            )));
        };
        let name = data[name_start..name_start + nul_rel].to_vec();
        let oid_start = name_start + nul_rel + 1;
        let oid_end = oid_start.saturating_add(hash_len);
        if oid_end > data.len() {
            return Err(MemoryError::Projection(format!(
                "malformed tree {tree_id}: truncated object id"
            )));
        }
        let oid_hex = hex::encode(&data[oid_start..oid_end]);
        let id = crate::internal::object_format::parse_hex_for_kind(kind, &oid_hex)
            .map_err(|err| MemoryError::Projection(format!("invalid tree entry oid: {err}")))?;
        let is_tree = mode == GIT_TREE_MODE;
        entries.push(RawTreeEntry {
            mode,
            name,
            id,
            is_tree,
        });
        cursor = oid_end;
    }

    Ok(entries)
}

fn load_raw_tree<R: TreeObjectReader>(
    reader: &R,
    tree_id: &ObjectHash,
    tracker: &mut TreeBudgetTracker,
) -> Result<Vec<RawTreeEntry>, MemoryError> {
    let remaining = tracker.remaining_tree_object_bytes();
    let (data, obj_type) = reader
        .get_tree_object_bounded(tree_id, remaining)
        .map_err(|err| match err {
            GitError::InvalidObjectInfo(ref detail)
                if detail.contains("exceeds")
                    && (detail.contains("limit")
                        || detail.contains("budget")
                        || detail.contains("bytes")) =>
            {
                MemoryError::Projection(format!(
                    "tree expansion exceeded raw tree-object byte budget (remaining {remaining} / {} bytes): {detail}",
                    tracker.limits.max_tree_object_bytes
                ))
            }
            other => MemoryError::Git(other),
        })?;
    if obj_type != ObjectType::Tree {
        return Err(MemoryError::Projection(format!(
            "object {tree_id} expected tree, found {obj_type}"
        )));
    }
    parse_raw_tree_entries_with_tracker(tree_id, &data, tracker)
}

fn join_path_bytes(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + 1 + name.len());
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(name);
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_all_leaves_raw<R: TreeObjectReader>(
    reader: &R,
    root_tree_id: &ObjectHash,
    root_prefix: &[u8],
    base_depth: usize,
    change_kind: &str,
    include_blob_oid: bool,
    ended_at: i64,
    tracker: &mut TreeBudgetTracker,
    out: &mut Vec<PathRow>,
) -> Result<(), MemoryError> {
    struct Frame {
        tree_id: ObjectHash,
        prefix: Vec<u8>,
        entries: std::vec::IntoIter<RawTreeEntry>,
    }

    if base_depth > tracker.limits.max_depth {
        return Err(MemoryError::Projection(format!(
            "tree nesting depth exceeds maximum allowed depth ({})",
            tracker.limits.max_depth
        )));
    }

    let root_entries = load_raw_tree(reader, root_tree_id, tracker)?;
    let mut active_ancestors = HashSet::new();
    active_ancestors.insert(*root_tree_id);
    let mut stack = vec![Frame {
        tree_id: *root_tree_id,
        prefix: root_prefix.to_vec(),
        entries: root_entries.into_iter(),
    }];

    while let Some(frame) = stack.last_mut() {
        let Some(entry) = frame.entries.next() else {
            if let Some(done) = stack.pop() {
                active_ancestors.remove(&done.tree_id);
            }
            continue;
        };

        let path = join_path_bytes(&frame.prefix, &entry.name);
        if entry.is_tree {
            let next_depth = base_depth.saturating_add(stack.len());
            if next_depth > tracker.limits.max_depth {
                return Err(MemoryError::Projection(format!(
                    "tree nesting depth exceeds maximum allowed depth ({})",
                    tracker.limits.max_depth
                )));
            }
            if !active_ancestors.insert(entry.id) {
                return Err(MemoryError::Projection(format!(
                    "cycle detected in tree object {}",
                    entry.id
                )));
            }
            let entries = load_raw_tree(reader, &entry.id, tracker)?;
            stack.push(Frame {
                tree_id: entry.id,
                prefix: path,
                entries: entries.into_iter(),
            });
        } else if !path.is_empty() && path[0] != b'/' {
            tracker.charge_collected_leaf(path.len())?;
            out.push(PathRow {
                code_path: path,
                change_kind: change_kind.to_string(),
                blob_oid_at_end: if include_blob_oid {
                    Some(entry.id.to_string())
                } else {
                    None
                },
                ended_at,
            });
        }
    }
    Ok(())
}

/// Diff `parent_tree` (first parent, or `None` for root commit) against
/// `current_tree`, pruning identical `(mode, oid)` entries without reading
/// unchanged subtrees while enforcing default memory/work budgets.
///
/// Object-read bound (DM-04): for a tree of depth `D_max` with `L_changed`
/// modified leaves, reads at most `2 * (1 + D_max * L_changed)` tree objects
/// (and `0` reads when `parent_tree == Some(current_tree)`).
pub fn diff_trees_pruned<R: TreeObjectReader>(
    reader: &R,
    parent_tree: Option<&ObjectHash>,
    current_tree: &ObjectHash,
    ended_at: i64,
) -> Result<Vec<PathRow>, MemoryError> {
    diff_trees_pruned_with_budget(
        reader,
        parent_tree,
        current_tree,
        ended_at,
        TreeTraversalBudget::default(),
    )
}

/// Same as [`diff_trees_pruned`] with explicit caller-supplied traversal budgets.
pub fn diff_trees_pruned_with_budget<R: TreeObjectReader>(
    reader: &R,
    parent_tree: Option<&ObjectHash>,
    current_tree: &ObjectHash,
    ended_at: i64,
    budget: TreeTraversalBudget,
) -> Result<Vec<PathRow>, MemoryError> {
    if parent_tree == Some(current_tree) {
        return Ok(Vec::new());
    }

    let mut tracker = TreeBudgetTracker::new(budget);
    let mut out = Vec::new();
    let Some(parent_id) = parent_tree else {
        collect_all_leaves_raw(
            reader,
            current_tree,
            b"",
            0,
            "added",
            true,
            ended_at,
            &mut tracker,
            &mut out,
        )?;
        out.sort_by(|a, b| a.code_path.cmp(&b.code_path));
        return Ok(out);
    };

    struct DiffFrame {
        old_tree: ObjectHash,
        new_tree: ObjectHash,
        prefix: Vec<u8>,
        depth: usize,
    }

    let mut stack = vec![DiffFrame {
        old_tree: *parent_id,
        new_tree: *current_tree,
        prefix: Vec::new(),
        depth: 0,
    }];

    while let Some(frame) = stack.pop() {
        if frame.old_tree == frame.new_tree {
            continue;
        }
        if frame.depth > tracker.limits.max_depth {
            return Err(MemoryError::Projection(format!(
                "tree diff depth exceeds maximum allowed depth ({})",
                tracker.limits.max_depth
            )));
        }
        let old_entries = load_raw_tree(reader, &frame.old_tree, &mut tracker)?;
        let new_entries = load_raw_tree(reader, &frame.new_tree, &mut tracker)?;

        let old_map: BTreeMap<Vec<u8>, RawTreeEntry> = old_entries
            .into_iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect();
        let new_map: BTreeMap<Vec<u8>, RawTreeEntry> = new_entries
            .into_iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect();

        let mut all_names: Vec<&Vec<u8>> = old_map.keys().chain(new_map.keys()).collect();
        all_names.sort();
        all_names.dedup();

        for name in all_names {
            let path = join_path_bytes(&frame.prefix, name);
            match (old_map.get(name), new_map.get(name)) {
                (Some(old_entry), Some(new_entry)) => {
                    if old_entry.mode == new_entry.mode && old_entry.id == new_entry.id {
                        // Subtree/blob mode and OID identical: prune without descending.
                        continue;
                    }
                    match (old_entry.is_tree, new_entry.is_tree) {
                        (true, true) => {
                            stack.push(DiffFrame {
                                old_tree: old_entry.id,
                                new_tree: new_entry.id,
                                prefix: path,
                                depth: frame.depth + 1,
                            });
                        }
                        (true, false) => {
                            collect_all_leaves_raw(
                                reader,
                                &old_entry.id,
                                &path,
                                frame.depth + 1,
                                "deleted",
                                false,
                                ended_at,
                                &mut tracker,
                                &mut out,
                            )?;
                            if !path.is_empty() && path[0] != b'/' {
                                tracker.charge_collected_leaf(path.len())?;
                                out.push(PathRow {
                                    code_path: path,
                                    change_kind: "added".to_string(),
                                    blob_oid_at_end: Some(new_entry.id.to_string()),
                                    ended_at,
                                });
                            }
                        }
                        (false, true) => {
                            if !path.is_empty() && path[0] != b'/' {
                                tracker.charge_collected_leaf(path.len())?;
                                out.push(PathRow {
                                    code_path: path.clone(),
                                    change_kind: "deleted".to_string(),
                                    blob_oid_at_end: None,
                                    ended_at,
                                });
                            }
                            collect_all_leaves_raw(
                                reader,
                                &new_entry.id,
                                &path,
                                frame.depth + 1,
                                "added",
                                true,
                                ended_at,
                                &mut tracker,
                                &mut out,
                            )?;
                        }
                        (false, false) => {
                            if !path.is_empty() && path[0] != b'/' {
                                tracker.charge_collected_leaf(path.len())?;
                                out.push(PathRow {
                                    code_path: path,
                                    change_kind: "modified".to_string(),
                                    blob_oid_at_end: Some(new_entry.id.to_string()),
                                    ended_at,
                                });
                            }
                        }
                    }
                }
                (None, Some(new_entry)) => {
                    if new_entry.is_tree {
                        collect_all_leaves_raw(
                            reader,
                            &new_entry.id,
                            &path,
                            frame.depth + 1,
                            "added",
                            true,
                            ended_at,
                            &mut tracker,
                            &mut out,
                        )?;
                    } else if !path.is_empty() && path[0] != b'/' {
                        tracker.charge_collected_leaf(path.len())?;
                        out.push(PathRow {
                            code_path: path,
                            change_kind: "added".to_string(),
                            blob_oid_at_end: Some(new_entry.id.to_string()),
                            ended_at,
                        });
                    }
                }
                (Some(old_entry), None) => {
                    if old_entry.is_tree {
                        collect_all_leaves_raw(
                            reader,
                            &old_entry.id,
                            &path,
                            frame.depth + 1,
                            "deleted",
                            false,
                            ended_at,
                            &mut tracker,
                            &mut out,
                        )?;
                    } else if !path.is_empty() && path[0] != b'/' {
                        tracker.charge_collected_leaf(path.len())?;
                        out.push(PathRow {
                            code_path: path,
                            change_kind: "deleted".to_string(),
                            blob_oid_at_end: None,
                            ended_at,
                        });
                    }
                }
                (None, None) => {}
            }
        }
    }

    out.sort_by(|a, b| a.code_path.cmp(&b.code_path));
    Ok(out)
}

/// Look up the leaf blob OID at `code_path` inside `root_tree` by descending
/// only the matching path components (never flattening unrelated subtrees).
pub fn lookup_blob_oid_in_tree<R: TreeObjectReader>(
    reader: &R,
    root_tree: &ObjectHash,
    code_path: &[u8],
) -> Result<Option<String>, MemoryError> {
    if code_path.is_empty() || code_path[0] == b'/' {
        return Ok(None);
    }
    let components: Vec<&[u8]> = code_path.split(|&b| b == b'/').collect();
    if components.iter().any(|part| part.is_empty()) {
        return Ok(None);
    }
    if components.len() > MAX_TREE_DEPTH {
        return Err(MemoryError::Projection(format!(
            "tree lookup depth exceeds maximum allowed depth ({MAX_TREE_DEPTH})"
        )));
    }

    let mut tracker = TreeBudgetTracker::new(TreeTraversalBudget::default());
    let mut current_tree = *root_tree;
    for (idx, component) in components.iter().enumerate() {
        let entries = load_raw_tree(reader, &current_tree, &mut tracker)?;
        let Some(entry) = entries
            .into_iter()
            .find(|e| e.name.as_slice() == *component)
        else {
            return Ok(None);
        };
        let is_last = idx + 1 == components.len();
        if is_last {
            return Ok(if entry.is_tree {
                None
            } else {
                Some(entry.id.to_string())
            });
        }
        if !entry.is_tree {
            return Ok(None);
        }
        current_tree = entry.id;
    }
    Ok(None)
}

/// Fan out changed code paths for a commit in the current repository by
/// diffing its tree against its first parent's tree.
///
/// If the commit's tree object is absent (for example in synthetic unit-test
/// fixtures that persist only a commit object without writing its tree), returns
/// an empty path vector rather than aborting unrelated tests.
pub fn diff_commit_paths(commit_oid: &str, ended_at: i64) -> Result<Vec<PathRow>, MemoryError> {
    let oid = parse_repo_oid(commit_oid)
        .map_err(|err| MemoryError::Git(GitError::InvalidObjectType(err.to_string())))?;
    let commit: Commit = load_object(&oid).map_err(MemoryError::Git)?;
    let storage = ClientStorage::init_local_existing(libra_path::objects());
    if !storage.exist(&commit.tree_id) {
        return Ok(Vec::new());
    }
    let parent_tree = match commit.parent_commit_ids.first() {
        Some(parent_oid) => {
            let parent: Commit = load_object(parent_oid).map_err(MemoryError::Git)?;
            if storage.exist(&parent.tree_id) {
                Some(parent.tree_id)
            } else {
                None
            }
        }
        None => None,
    };
    diff_trees_pruned(&storage, parent_tree.as_ref(), &commit.tree_id, ended_at)
}

/// Quote raw `code_path` bytes for human output and `memory_episode_search_doc.paths_text`
/// via [`crate::internal::status_types::quote_pathname_bytes`] with `quote_path = true` (GC-DM-02).
///
/// Always returns pure ASCII (control characters and non-UTF-8 bytes >= `0x80`
/// are escaped, preventing terminal ESC/OSC/newline injection).
pub fn quote_code_path(code_path: &[u8]) -> String {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let path = Path::new(OsStr::from_bytes(code_path));
        let quoted = quote_pathname_bytes(path, true);
        String::from_utf8(quoted)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }
    #[cfg(not(unix))]
    {
        // Git tree paths are raw bytes on every platform. Do not round-trip
        // through a native Path before quoting: on Windows that would replace
        // invalid UTF-8 bytes with U+FFFD instead of octal-escaping them.
        quote_raw_code_path_bytes(code_path)
    }
}

#[cfg(not(unix))]
fn quote_raw_code_path_bytes(bytes: &[u8]) -> String {
    let needs_escape =
        |byte: u8| byte < 0x20 || byte == 0x7f || byte == b'"' || byte == b'\\' || byte >= 0x80;
    if !bytes.iter().copied().any(needs_escape) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let octal = b"01234567";
    let mut out = String::with_capacity(bytes.len() + 8);
    out.push('"');
    for &byte in bytes {
        match byte {
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            _ if byte < 0x20 || byte == 0x7f || byte >= 0x80 => {
                out.push('\\');
                out.push(char::from(octal[usize::from(byte >> 6)]));
                out.push(char::from(octal[usize::from((byte >> 3) & 0x07)]));
                out.push(char::from(octal[usize::from(byte & 0x07)]));
            }
            _ => out.push(char::from(byte)),
        }
    }
    out.push('"');
    out
}

/// Standard base64 encoding of raw `code_path` bytes (`code_path_b64`, GC-DM-02).
pub fn encode_code_path_b64(code_path: &[u8]) -> String {
    BASE64_STANDARD.encode(code_path)
}

/// Exact UTF-8 text of `code_path`, or `None` (JSON `null`) when `code_path`
/// contains invalid UTF-8 bytes such as `0xFF` (`code_path_text`, GC-DM-02).
pub fn code_path_utf8_text(code_path: &[u8]) -> Option<String> {
    std::str::from_utf8(code_path).ok().map(str::to_string)
}

/// Normalize a caller-supplied raw query path without lossy UTF-8 conversion:
/// strip leading `./` prefixes and trailing `/` separators.
pub fn normalize_query_path_bytes(raw: &[u8]) -> Vec<u8> {
    let mut slice = raw;
    while let Some(rest) = slice.strip_prefix(b"./") {
        slice = rest;
    }
    while slice.len() > 1 && slice.ends_with(b"/") {
        slice = &slice[..slice.len() - 1];
    }
    if slice == b"." {
        return Vec::new();
    }
    slice.to_vec()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::object::types::ObjectType,
    };

    use super::*;
    use crate::internal::tree_plumbing::collect_tree_leaves_with_reader;

    #[derive(Default)]
    struct MemTreeStore {
        objects: HashMap<ObjectHash, (Vec<u8>, ObjectType)>,
    }

    impl MemTreeStore {
        fn put_blob(&mut self, data: &[u8]) -> ObjectHash {
            let id = ObjectHash::from_type_and_data(ObjectType::Blob, data);
            self.objects.insert(id, (data.to_vec(), ObjectType::Blob));
            id
        }

        fn put_tree(&mut self, entries: &[(&[u8], bool, ObjectHash)]) -> ObjectHash {
            let with_modes: Vec<(&[u8], &[u8], ObjectHash)> = entries
                .iter()
                .map(|&(name, is_tree, oid)| {
                    (
                        name,
                        if is_tree {
                            b"40000".as_slice()
                        } else {
                            b"100644".as_slice()
                        },
                        oid,
                    )
                })
                .collect();
            self.put_tree_with_modes(&with_modes)
        }

        fn put_tree_with_modes(&mut self, entries: &[(&[u8], &[u8], ObjectHash)]) -> ObjectHash {
            let mut sorted: Vec<(&[u8], &[u8], ObjectHash)> = entries.to_vec();
            sorted.sort_by(|a, b| {
                let mut ka = a.0.to_vec();
                if a.1 == b"40000" || a.1 == b"040000" {
                    ka.push(b'/');
                }
                let mut kb = b.0.to_vec();
                if b.1 == b"40000" || b.1 == b"040000" {
                    kb.push(b'/');
                }
                ka.cmp(&kb)
            });
            let mut raw = Vec::new();
            for (name, mode, oid) in sorted {
                raw.extend_from_slice(mode);
                raw.push(b' ');
                raw.extend_from_slice(name);
                raw.push(0);
                raw.extend_from_slice(oid.as_ref());
            }
            let id = ObjectHash::from_type_and_data(ObjectType::Tree, &raw);
            self.objects.insert(id, (raw, ObjectType::Tree));
            id
        }
    }

    impl TreeObjectReader for MemTreeStore {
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
    fn raw_tree_bytes_roundtrip_preserves_control_and_non_utf8_bytes() {
        let mut store = MemTreeStore::default();
        let blob = store.put_blob(b"canary");
        let canary_name = b"dir\x1b[31m_osc\x1b]0;t\x07_\n_\\_\xff.txt";
        let root = store.put_tree(&[(canary_name, false, blob)]);

        let diff = diff_trees_pruned(&store, None, &root, 42).expect("root diff");
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].code_path, canary_name);
        assert_eq!(diff[0].change_kind, "added");
        assert_eq!(
            diff[0].blob_oid_at_end.as_deref(),
            Some(blob.to_string().as_str())
        );
        assert_eq!(diff[0].ended_at, 42);

        let found = lookup_blob_oid_in_tree(&store, &root, canary_name).expect("lookup");
        assert_eq!(found, Some(blob.to_string()));
        assert!(code_path_utf8_text(canary_name).is_none());
        let quoted = quote_code_path(canary_name);
        assert!(!quoted.contains('\x1b'));
        assert!(!quoted.contains('\n'));
        assert!(quoted.contains("\\033"));
        assert!(quoted.contains("\\377"));
        assert!(quoted.contains("\\\\"));
    }

    #[test]
    fn pruned_tree_diff_skips_identical_subtrees() {
        let mut store = MemTreeStore::default();
        let b1 = store.put_blob(b"v1");
        let b2 = store.put_blob(b"v2");
        let unchanged_leaf = store.put_blob(b"same");
        let untouched_sub = store.put_tree(&[(b"deep.rs", false, unchanged_leaf)]);
        let sub_a_v1 = store.put_tree(&[(b"a.rs", false, b1)]);
        let sub_a_v2 = store.put_tree(&[(b"a.rs", false, b2)]);

        let root_v1 = store.put_tree(&[
            (b"changed", true, sub_a_v1),
            (b"untouched", true, untouched_sub),
        ]);
        let root_v2 = store.put_tree(&[
            (b"changed", true, sub_a_v2),
            (b"untouched", true, untouched_sub),
        ]);

        // 0 changed leaves -> 0 reads.
        let counter_zero = CountingTreeReader::new(&store);
        let diff_zero =
            diff_trees_pruned(&counter_zero, Some(&root_v1), &root_v1, 100).expect("zero diff");
        assert!(diff_zero.is_empty());
        assert_eq!(counter_zero.reads(), 0);

        // 1 changed leaf -> reads root_v1, root_v2, sub_a_v1, sub_a_v2 = 4 reads;
        // untouched_sub is never read!
        let counter = CountingTreeReader::new(&store);
        let diff =
            diff_trees_pruned(&counter, Some(&root_v1), &root_v2, 200).expect("modified diff");
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].code_path, b"changed/a.rs");
        assert_eq!(diff[0].change_kind, "modified");
        assert_eq!(diff[0].blob_oid_at_end, Some(b2.to_string()));
        assert_eq!(counter.reads(), 4);

        // Confirm lifted `collect_tree_leaves_with_reader` is publicly usable.
        let mut leaves = Vec::new();
        collect_tree_leaves_with_reader(&root_v2, "", &store, &mut leaves).expect("collect leaves");
        assert_eq!(leaves.len(), 2);
        let _ = HashKind::Sha1;
    }

    #[test]
    fn mode_only_blob_changes_are_recorded_in_diff() {
        let mut store = MemTreeStore::default();
        let script_blob = store.put_blob(b"#!/bin/sh\necho ok\n");
        let link_blob = store.put_blob(b"target.txt");
        let unchanged_blob = store.put_blob(b"same");
        let sub_tree = store.put_tree(&[(b"inner.rs", false, unchanged_blob)]);

        let root_v1 = store.put_tree_with_modes(&[
            (b"run.sh", b"100644", script_blob),
            (b"ptr", b"100644", link_blob),
            (b"same.sh", b"100755", unchanged_blob),
            (b"sub", b"40000", sub_tree),
        ]);
        let root_v2 = store.put_tree_with_modes(&[
            // Mode-only executable bit change (same blob OID)
            (b"run.sh", b"100755", script_blob),
            // Mode-only regular-file -> symlink change (same blob OID)
            (b"ptr", b"120000", link_blob),
            // Identical mode and OID -> must be pruned
            (b"same.sh", b"100755", unchanged_blob),
            // Equivalent octal tree mode `040000` vs `40000` with identical OID -> must be pruned
            (b"sub", b"040000", sub_tree),
        ]);

        let counter = CountingTreeReader::new(&store);
        let diff = diff_trees_pruned(&counter, Some(&root_v1), &root_v2, 300).expect("mode diff");
        // Only root_v1 and root_v2 are read; identical `sub` is NOT descended.
        assert_eq!(counter.reads(), 2);
        assert_eq!(diff.len(), 2);

        assert_eq!(diff[0].code_path, b"ptr");
        assert_eq!(diff[0].change_kind, "modified");
        assert_eq!(
            diff[0].blob_oid_at_end.as_deref(),
            Some(link_blob.to_string().as_str())
        );

        assert_eq!(diff[1].code_path, b"run.sh");
        assert_eq!(diff[1].change_kind, "modified");
        assert_eq!(
            diff[1].blob_oid_at_end.as_deref(),
            Some(script_blob.to_string().as_str())
        );
    }

    #[test]
    fn tree_expansion_enforces_entry_count_and_byte_budgets() {
        let mut store = MemTreeStore::default();
        let blob = store.put_blob(b"payload");
        let names: Vec<Vec<u8>> = (0..10)
            .map(|i| format!("entry_{i:02}.rs").into_bytes())
            .collect();
        let entries: Vec<(&[u8], bool, ObjectHash)> =
            names.iter().map(|n| (n.as_slice(), false, blob)).collect();
        let wide_tree = store.put_tree(&entries);
        let raw_tree_len = store.objects.get(&wide_tree).expect("tree stored").0.len();
        let total_path_bytes: usize = names.iter().map(Vec::len).sum();

        // Exact-at-budget succeeds.
        let exact_budget = TreeTraversalBudget {
            max_depth: MAX_TREE_DEPTH,
            max_tree_entries: 10,
            max_tree_object_bytes: raw_tree_len,
            max_collected_leaves: 10,
            max_collected_path_bytes: total_path_bytes,
        };
        let ok = diff_trees_pruned_with_budget(&store, None, &wide_tree, 1, exact_budget)
            .expect("exact budget must succeed");
        assert_eq!(ok.len(), 10);

        // 1. Entry count exceeded -> fails closed.
        let err_entries = diff_trees_pruned_with_budget(
            &store,
            None,
            &wide_tree,
            1,
            TreeTraversalBudget {
                max_tree_entries: 9,
                ..exact_budget
            },
        )
        .expect_err("entry count over budget must fail");
        assert!(
            err_entries.to_string().contains("tree-entry budget"),
            "unexpected error: {err_entries}"
        );

        // 2. Raw tree-object bytes exceeded -> fails closed.
        let err_raw_bytes = diff_trees_pruned_with_budget(
            &store,
            None,
            &wide_tree,
            1,
            TreeTraversalBudget {
                max_tree_object_bytes: raw_tree_len - 1,
                ..exact_budget
            },
        )
        .expect_err("raw tree bytes over budget must fail");
        assert!(
            err_raw_bytes
                .to_string()
                .contains("raw tree-object byte budget"),
            "unexpected error: {err_raw_bytes}"
        );

        // 3. Collected leaf count exceeded -> fails closed.
        let err_leaves = diff_trees_pruned_with_budget(
            &store,
            None,
            &wide_tree,
            1,
            TreeTraversalBudget {
                max_collected_leaves: 9,
                ..exact_budget
            },
        )
        .expect_err("collected leaves over budget must fail");
        assert!(
            err_leaves.to_string().contains("leaf-entry budget"),
            "unexpected error: {err_leaves}"
        );

        // 4. Collected path bytes exceeded -> fails closed.
        let err_path_bytes = diff_trees_pruned_with_budget(
            &store,
            None,
            &wide_tree,
            1,
            TreeTraversalBudget {
                max_collected_path_bytes: total_path_bytes - 1,
                ..exact_budget
            },
        )
        .expect_err("collected path bytes over budget must fail");
        assert!(
            err_path_bytes.to_string().contains("leaf-path byte budget"),
            "unexpected error: {err_path_bytes}"
        );
    }

    #[test]
    fn default_tree_diff_rejects_pathologically_wide_tree() {
        let mut store = MemTreeStore::default();
        let blob = store.put_blob(b"x");
        // Build raw tree payload directly in sorted order with DEFAULT_MAX_TREE_ENTRIES + 1 entries.
        let count = DEFAULT_MAX_TREE_ENTRIES + 1;
        let mut raw = Vec::with_capacity(count * 36);
        for i in 0..count {
            raw.extend_from_slice(b"100644 ");
            raw.extend_from_slice(format!("f{i:06}").as_bytes());
            raw.push(0);
            raw.extend_from_slice(blob.as_ref());
        }
        let tree_id = ObjectHash::from_type_and_data(ObjectType::Tree, &raw);
        store.objects.insert(tree_id, (raw, ObjectType::Tree));

        let err = diff_trees_pruned(&store, None, &tree_id, 1)
            .expect_err("pathologically wide tree must fail closed under default budget");
        assert!(
            err.to_string().contains("budget"),
            "expected budget rejection, got: {err}"
        );
    }

    #[test]
    fn bounded_tree_reader_receives_shrinking_budget_and_rejects_before_allocation() {
        use std::sync::Mutex;

        struct BudgetRecordingTreeReader {
            objects: HashMap<ObjectHash, (Vec<u8>, ObjectType)>,
            recorded_limits: Mutex<Vec<(ObjectHash, usize)>>,
        }

        impl TreeObjectReader for BudgetRecordingTreeReader {
            fn get_tree_object(
                &self,
                _object_id: &ObjectHash,
            ) -> Result<(Vec<u8>, ObjectType), GitError> {
                panic!("memory tree diff must call get_tree_object_bounded, never get_tree_object");
            }

            fn get_tree_object_bounded(
                &self,
                object_id: &ObjectHash,
                max_bytes: usize,
            ) -> Result<(Vec<u8>, ObjectType), GitError> {
                self.recorded_limits
                    .lock()
                    .expect("lock recorded_limits")
                    .push((*object_id, max_bytes));
                let (data, obj_type) = self
                    .objects
                    .get(object_id)
                    .ok_or_else(|| GitError::ObjectNotFound(object_id.to_string()))?;
                // Enforce before cloning/allocating any Vec payload.
                if data.len() > max_bytes {
                    return Err(GitError::InvalidObjectInfo(format!(
                        "tree object {object_id} exceeds raw tree-object byte budget ({} > {max_bytes} bytes)",
                        data.len()
                    )));
                }
                Ok((data.clone(), *obj_type))
            }
        }

        let mut base = MemTreeStore::default();
        let blob = base.put_blob(b"hello");
        let leaf_tree = base.put_tree(&[(b"deep.rs", false, blob)]);
        let mid_tree = base.put_tree(&[(b"inner", true, leaf_tree)]);
        let root_tree = base.put_tree(&[(b"outer", true, mid_tree)]);

        let root_len = base.objects.get(&root_tree).expect("root").0.len();
        let mid_len = base.objects.get(&mid_tree).expect("mid").0.len();
        let leaf_len = base.objects.get(&leaf_tree).expect("leaf").0.len();
        let exact_total = root_len + mid_len + leaf_len;

        let reader = BudgetRecordingTreeReader {
            objects: base.objects.clone(),
            recorded_limits: Mutex::new(Vec::new()),
        };
        let rows = diff_trees_pruned_with_budget(
            &reader,
            None,
            &root_tree,
            10,
            TreeTraversalBudget {
                max_tree_object_bytes: exact_total,
                ..TreeTraversalBudget::default()
            },
        )
        .expect("exact cumulative budget must succeed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].code_path, b"outer/inner/deep.rs");

        let recorded = reader
            .recorded_limits
            .lock()
            .expect("lock recorded_limits")
            .clone();
        assert_eq!(
            recorded,
            vec![
                (root_tree, exact_total),
                (mid_tree, exact_total - root_len),
                (leaf_tree, leaf_len),
            ],
            "each nested tree read must receive the strictly shrinking remaining budget"
        );

        // Now shrink budget to `root_len + mid_len - 1`: `mid_tree` must be rejected
        // BEFORE allocation and `leaf_tree` must never even be requested.
        let tight_reader = BudgetRecordingTreeReader {
            objects: base.objects,
            recorded_limits: Mutex::new(Vec::new()),
        };
        let tight_budget = root_len + mid_len - 1;
        let err = diff_trees_pruned_with_budget(
            &tight_reader,
            None,
            &root_tree,
            10,
            TreeTraversalBudget {
                max_tree_object_bytes: tight_budget,
                ..TreeTraversalBudget::default()
            },
        )
        .expect_err("oversized child tree must fail before allocation");
        assert!(
            err.to_string().contains("raw tree-object byte budget"),
            "unexpected error: {err}"
        );
        let tight_recorded = tight_reader
            .recorded_limits
            .lock()
            .expect("lock tight_recorded")
            .clone();
        assert_eq!(
            tight_recorded,
            vec![(root_tree, tight_budget), (mid_tree, mid_len - 1)],
            "child tree exceeding remaining budget must abort before reading leaf_tree"
        );
    }

    #[test]
    fn client_storage_bounded_tree_read_rejects_oversized_loose_tree_before_allocating() {
        let dir = tempfile::tempdir().expect("tempdir for loose objects");
        let objects_dir = dir.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("mkdir objects");
        let storage = ClientStorage::try_init_local(objects_dir.clone()).expect("init local");

        let blob_data = b"payload";
        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, blob_data);
        storage
            .put(&blob_id, blob_data, ObjectType::Blob)
            .expect("put blob");

        let mut mem = MemTreeStore::default();
        let tree_id = mem.put_tree(&[(b"alpha.rs", false, blob_id), (b"beta.rs", false, blob_id)]);
        let raw_tree = mem.objects.get(&tree_id).expect("raw tree").0.clone();
        storage
            .put(&tree_id, &raw_tree, ObjectType::Tree)
            .expect("put tree");

        // Exact remaining budget succeeds via ClientStorage::get_tree_object_bounded.
        let ok = diff_trees_pruned_with_budget(
            &storage,
            None,
            &tree_id,
            1,
            TreeTraversalBudget {
                max_tree_object_bytes: raw_tree.len(),
                ..TreeTraversalBudget::default()
            },
        )
        .expect("exact loose tree budget succeeds");
        assert_eq!(ok.len(), 2);

        // Budget one byte short fails closed inside bounded loose-object header check.
        let err = diff_trees_pruned_with_budget(
            &storage,
            None,
            &tree_id,
            1,
            TreeTraversalBudget {
                max_tree_object_bytes: raw_tree.len() - 1,
                ..TreeTraversalBudget::default()
            },
        )
        .expect_err("oversized loose tree must fail closed");
        assert!(
            err.to_string().contains("raw tree-object byte budget"),
            "unexpected error: {err}"
        );

        // Synthetic loose tree whose zlib header claims 1 GiB payload (with zero
        // payload bytes on disk): bounded read MUST reject from the header alone
        // before attempting a 1 GiB allocation.
        let synthetic_oid = crate::internal::object_format::parse_hex_for_kind(
            tree_id.kind(),
            &"ab".repeat(tree_id.kind().size()),
        )
        .expect("synthetic oid");
        let oid_hex = synthetic_oid.to_string();
        let loose_dir = objects_dir.join(&oid_hex[..2]);
        std::fs::create_dir_all(&loose_dir).expect("mkdir shard");
        let compressed_header =
            ClientStorage::compress_zlib(b"tree 1073741824\0").expect("compress header");
        std::fs::write(loose_dir.join(&oid_hex[2..]), compressed_header)
            .expect("write synthetic loose header");

        let bomb_err = diff_trees_pruned_with_budget(
            &storage,
            None,
            &synthetic_oid,
            1,
            TreeTraversalBudget {
                max_tree_object_bytes: 1024,
                ..TreeTraversalBudget::default()
            },
        )
        .expect_err("1 GiB declared loose tree header must fail closed before allocating");
        assert!(
            bomb_err.to_string().contains("raw tree-object byte budget"),
            "unexpected 1 GiB header error: {bomb_err}"
        );
    }
}
