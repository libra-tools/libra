//! Extension traits for Tree/Commit/Blob to load from storage, expand items recursively with modes, save blobs, and support LFS-backed files.

use std::{
    collections::HashSet,
    fs,
    io::{self, BufReader, Read},
    path::{Path, PathBuf},
};

use colored::Colorize;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        blob::Blob,
        commit::Commit,
        tag::Tag as GitTag,
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    },
};

use crate::utils::{client_storage::ClientStorage, lfs, path_ntfs, util};

/// Maximum nested tree depth allowed during iterative tree expansion.
const MAX_TREE_DEPTH: usize = 4096;
/// Maximum leaf entries (and subtree descents) allowed during tree expansion.
const MAX_TREE_ENTRIES: usize = 1_000_000;

/// A recursive tree expansion failed before a complete snapshot was available.
#[derive(Debug, thiserror::Error)]
#[error("cannot read tree '{oid}': {source}")]
pub struct TreeExpansionError {
    pub oid: ObjectHash,
    #[source]
    pub source: GitError,
}

pub trait TreeExt {
    fn load(hash: &ObjectHash) -> io::Result<Tree>;
    fn try_load(hash: &ObjectHash) -> Option<Tree>;
    fn get_plain_items(&self) -> io::Result<Vec<(PathBuf, ObjectHash)>>;
    /// Get all the items in the tree recursively with mode information
    /// Returns (path, hash, mode) tuples
    fn get_plain_items_with_mode(&self) -> io::Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>>;
    fn get_items_with_mode(&self) -> io::Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>>;
}

/// Expand nested trees iteratively without panicking, overflowing the call
/// stack, or returning a partial snapshot.
/// Gitlinks remain leaf entries; their commit objects need not exist locally.
///
/// Storage is resolved the first time a nested tree is actually read, then
/// reused for the rest of this expansion. An empty tree does not open storage.
/// The first read failure is still attributed to the subtree being expanded.
pub fn try_get_plain_items_with_mode(
    tree: &Tree,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, TreeExpansionError> {
    let mut storage = None;
    try_get_plain_items_with_limits(tree, &mut storage, MAX_TREE_DEPTH, MAX_TREE_ENTRIES)
}

pub fn try_get_plain_items_with_storage(
    tree: &Tree,
    storage: &ClientStorage,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, TreeExpansionError> {
    let mut storage = Some(storage.clone());
    try_get_plain_items_with_limits(tree, &mut storage, MAX_TREE_DEPTH, MAX_TREE_ENTRIES)
}

/// Read-only helper: load `tree_id` and iteratively expand every leaf entry
/// with its mode using a single cached object-storage handle. Fails closed on
/// missing, corrupt, cyclic, over-deep, or oversized trees without returning a
/// partial snapshot.
pub fn try_load_tree_plain_items_with_mode(
    tree_id: &ObjectHash,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, TreeExpansionError> {
    let storage = util::try_objects_storage().map_err(|err| TreeExpansionError {
        oid: *tree_id,
        source: GitError::IOError(err),
    })?;
    let data = storage.get(tree_id).map_err(|source| TreeExpansionError {
        oid: *tree_id,
        source,
    })?;
    let tree = Tree::from_bytes(&data, *tree_id).map_err(|source| TreeExpansionError {
        oid: *tree_id,
        source,
    })?;
    try_get_plain_items_with_storage(&tree, &storage)
}

enum TreeFrameItems<'a> {
    Borrowed(&'a [TreeItem]),
    Owned(Vec<TreeItem>),
}

impl TreeFrameItems<'_> {
    fn get(&self, index: usize) -> Option<&TreeItem> {
        match self {
            Self::Borrowed(slice) => slice.get(index),
            Self::Owned(vec) => vec.get(index),
        }
    }
}

struct TreeFrame<'a> {
    tree_id: ObjectHash,
    prefix: PathBuf,
    depth: usize,
    items: TreeFrameItems<'a>,
    next_index: usize,
}

fn join_relative_tree_path(prefix: &Path, name: &str) -> PathBuf {
    if prefix.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        let prefix = prefix.to_string_lossy();
        if prefix.ends_with('/') {
            PathBuf::from(format!("{prefix}{name}"))
        } else {
            PathBuf::from(format!("{prefix}/{name}"))
        }
    }
}

fn validate_tree_item_name(item: &TreeItem) -> io::Result<()> {
    path_ntfs::validate_tree_entry_name(&item.name).map_err(|violation| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsafe tree entry name {:?}: {violation}", item.name),
        )
    })
}

fn try_get_plain_items_with_limits(
    tree: &Tree,
    storage: &mut Option<ClientStorage>,
    max_depth: usize,
    max_entries: usize,
) -> Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>, TreeExpansionError> {
    let mut items = Vec::new();
    let mut ancestors = HashSet::new();
    ancestors.insert(tree.id);

    let mut stack = vec![TreeFrame {
        tree_id: tree.id,
        prefix: PathBuf::new(),
        depth: 0,
        items: TreeFrameItems::Borrowed(&tree.tree_items),
        next_index: 0,
    }];
    let mut visited_subtrees: usize = 0;

    while let Some(frame) = stack.last_mut() {
        let Some(item) = frame.items.get(frame.next_index) else {
            if let Some(done) = stack.pop() {
                ancestors.remove(&done.tree_id);
            }
            continue;
        };
        frame.next_index += 1;

        let frame_tree_id = frame.tree_id;
        let frame_depth = frame.depth;
        let item_mode = item.mode;
        let item_id = item.id;
        if let Err(violation) = path_ntfs::validate_tree_entry_name(&item.name) {
            return Err(TreeExpansionError {
                oid: frame_tree_id,
                source: GitError::IOError(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "tree '{frame_tree_id}' contains unsafe entry name {:?}: {violation}",
                        item.name
                    ),
                )),
            });
        }
        let item_path = join_relative_tree_path(&frame.prefix, &item.name);

        if item_mode != TreeItemMode::Tree {
            if items.len() >= max_entries {
                return Err(TreeExpansionError {
                    oid: frame_tree_id,
                    source: GitError::IOError(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "tree expansion exceeded maximum entry limit ({max_entries}) while expanding tree '{frame_tree_id}'"
                        ),
                    )),
                });
            }
            items.push((item_path, item_id, item_mode));
            continue;
        }

        if ancestors.contains(&item_id) {
            return Err(TreeExpansionError {
                oid: item_id,
                source: GitError::IOError(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("cycle detected while expanding tree '{item_id}'"),
                )),
            });
        }

        let next_depth = frame_depth.saturating_add(1);
        if next_depth > max_depth {
            return Err(TreeExpansionError {
                oid: item_id,
                source: GitError::IOError(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "tree nesting depth exceeded limit ({max_depth}) while expanding tree '{item_id}'"
                    ),
                )),
            });
        }

        if visited_subtrees >= max_entries {
            return Err(TreeExpansionError {
                oid: item_id,
                source: GitError::IOError(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "tree expansion exceeded maximum subtree limit ({max_entries}) while expanding tree '{item_id}'"
                    ),
                )),
            });
        }
        visited_subtrees += 1;

        let resolved =
            match storage {
                Some(storage) => storage,
                None => storage.insert(util::try_objects_storage().map_err(|err| {
                    TreeExpansionError {
                        oid: item_id,
                        source: GitError::IOError(err),
                    }
                })?),
            };
        let data = resolved
            .get(&item_id)
            .map_err(|source| TreeExpansionError {
                oid: item_id,
                source,
            })?;
        let subtree = Tree::from_bytes(&data, item_id).map_err(|source| TreeExpansionError {
            oid: item_id,
            source,
        })?;

        ancestors.insert(subtree.id);
        stack.push(TreeFrame {
            tree_id: subtree.id,
            prefix: item_path,
            depth: next_depth,
            items: TreeFrameItems::Owned(subtree.tree_items),
            next_index: 0,
        });
    }

    Ok(items)
}

pub fn load_tree_with_storage(storage: &ClientStorage, hash: &ObjectHash) -> io::Result<Tree> {
    let tree_data = storage.get(hash).map_err(|err| {
        io::Error::other(format!(
            "Tree::load({hash}): failed to read object from storage: {err}"
        ))
    })?;
    Tree::from_bytes(&tree_data, *hash).map_err(|err| {
        io::Error::other(format!(
            "Tree::load({hash}): failed to decode tree bytes: {err:?}"
        ))
    })
}

pub fn load_commit_with_storage(storage: &ClientStorage, hash: &ObjectHash) -> io::Result<Commit> {
    let commit_data = storage.get(hash).map_err(|err| {
        io::Error::other(format!(
            "Commit::load({hash}): failed to read object from storage: {err}"
        ))
    })?;
    Commit::from_bytes(&commit_data, *hash).map_err(|err| {
        io::Error::other(format!(
            "Commit::load({hash}): failed to decode commit bytes: {err:?}"
        ))
    })
}

/// Parse a repository object hash according to the active repository hash kind.
pub fn parse_object_hash(hex_str: &str) -> Option<ObjectHash> {
    crate::internal::object_format::parse_repo_oid(hex_str).ok()
}

/// Push all direct object references of `oid` onto `stack` during reachability traversal.
pub fn extend_object_references(
    oid: ObjectHash,
    kind: ObjectType,
    data: &[u8],
    shallow: bool,
    stack: &mut Vec<ObjectHash>,
) -> Result<(), GitError> {
    match kind {
        ObjectType::Commit => {
            let commit = Commit::from_bytes(data, oid)?;
            stack.push(commit.tree_id);
            if !shallow {
                stack.extend(commit.parent_commit_ids);
            }
        }
        ObjectType::Tree => {
            let tree = Tree::from_bytes(data, oid)?;
            stack.extend(
                tree.tree_items
                    .into_iter()
                    .filter(|item| item.mode != TreeItemMode::Commit)
                    .map(|item| item.id),
            );
        }
        ObjectType::Tag => stack.push(GitTag::from_bytes(data, oid)?.object_hash),
        ObjectType::Blob => {}
        other => {
            return Err(GitError::InvalidObjectInfo(format!(
                "unsupported reachable object type {other}"
            )));
        }
    }
    Ok(())
}

pub trait CommitExt {
    fn load(hash: &ObjectHash) -> io::Result<Commit>;
    fn try_load(hash: &ObjectHash) -> Option<Commit>;
}

pub trait BlobExt {
    fn load(hash: &ObjectHash) -> io::Result<Blob>;
    fn from_file(path: impl AsRef<Path>) -> Blob;
    fn from_lfs_file(path: impl AsRef<Path>) -> Blob;
    fn save(&self) -> std::io::Result<ObjectHash>;
    fn try_save(&self) -> std::io::Result<ObjectHash> {
        self.save()
    }
}

impl TreeExt for Tree {
    /// Load a tree object by hash.
    ///
    /// A missing object, a storage read failure, or corrupt bytes returns
    /// `Err` naming the hash. [`TreeExt::try_load`] maps those failures to `None`.
    fn load(hash: &ObjectHash) -> io::Result<Tree> {
        load_tree_with_storage(&util::try_objects_storage()?, hash)
    }

    fn try_load(hash: &ObjectHash) -> Option<Tree> {
        let storage = util::try_objects_storage().ok()?;
        storage
            .get(hash)
            .ok()
            .and_then(|tree_data| Tree::from_bytes(&tree_data, *hash).ok())
    }

    /// Get all the items in the tree recursively (to workdir path)
    fn get_plain_items(&self) -> io::Result<Vec<(PathBuf, ObjectHash)>> {
        let mut items = Vec::new();
        for item in self.tree_items.iter() {
            validate_tree_item_name(item)?;
            if item.mode != TreeItemMode::Tree {
                // `160000` gitlink entries (submodules) reference commits that are
                // not guaranteed to exist in this repository's object database.
                // Treat them as unsupported for plain-file expansion to avoid
                // panicking later when callers assume Blob objects.
                if item.mode == TreeItemMode::Commit {
                    eprintln!(
                        "{}",
                        format!(
                            "Warning: Submodule '{}' is not supported yet; skipping checkout entry",
                            item.name
                        )
                        .red()
                    );
                    continue;
                }
                // Not Tree, maybe Blob, link, etc.
                items.push((PathBuf::from(&item.name), item.id));
            } else {
                let sub_tree = Tree::load(&item.id)?;
                let sub_entries = sub_tree.get_plain_items()?;
                let prefix = PathBuf::from(&item.name);
                items.extend(sub_entries.into_iter().map(|(path, hash)| {
                    (
                        join_relative_tree_path(&prefix, path.to_string_lossy().as_ref()),
                        hash,
                    )
                }));
            }
        }
        Ok(items)
    }

    /// Get all the items in the tree recursively with mode information
    fn get_plain_items_with_mode(&self) -> io::Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>> {
        let mut items = Vec::new();
        for item in self.tree_items.iter() {
            validate_tree_item_name(item)?;
            if item.mode != TreeItemMode::Tree {
                // Not Tree, maybe Blob, link, etc.
                items.push((PathBuf::from(&item.name), item.id, item.mode));
            } else {
                let sub_tree = Tree::load(&item.id)?;
                let sub_entries = sub_tree.get_plain_items_with_mode()?;
                let prefix = PathBuf::from(&item.name);

                // Use extend() instead of append() to avoid intermediate allocation
                items.extend(sub_entries.into_iter().map(|(path, hash, mode)| {
                    (
                        join_relative_tree_path(&prefix, path.to_string_lossy().as_ref()),
                        hash,
                        mode,
                    )
                }));
            }
        }
        Ok(items)
    }

    /// Get all the items in the tree recursively with mode information
    fn get_items_with_mode(&self) -> io::Result<Vec<(PathBuf, ObjectHash, TreeItemMode)>> {
        let mut items = Vec::new();
        items.push((PathBuf::from("/"), self.id, TreeItemMode::Tree));
        for item in self.tree_items.iter() {
            validate_tree_item_name(item)?;
            if item.mode != TreeItemMode::Tree {
                // Not Tree, maybe Blob, link, etc.
                items.push((PathBuf::from(&item.name), item.id, item.mode));
            } else {
                let sub_tree = Tree::load(&item.id)?;
                let sub_entries = sub_tree.get_items_with_mode()?;
                let prefix = PathBuf::from(&item.name);

                // Use extend() instead of append() to avoid intermediate allocation
                items.extend(sub_entries.into_iter().map(|(path, hash, mode)| {
                    (
                        join_relative_tree_path(&prefix, path.to_string_lossy().as_ref()),
                        hash,
                        mode,
                    )
                }));
            }
        }
        Ok(items)
    }
}

impl CommitExt for Commit {
    /// Load a commit object by hash.
    ///
    /// A missing object, a storage read failure, or corrupt bytes returns
    /// `Err` naming the hash. [`CommitExt::try_load`] maps those failures to `None`.
    fn load(hash: &ObjectHash) -> io::Result<Commit> {
        load_commit_with_storage(&util::try_objects_storage()?, hash)
    }

    fn try_load(hash: &ObjectHash) -> Option<Commit> {
        let storage = util::try_objects_storage().ok()?;
        storage
            .get(hash)
            .ok()
            .and_then(|commit_data| Commit::from_bytes(&commit_data, *hash).ok())
    }
}

impl BlobExt for Blob {
    /// Load a blob object by hash.
    ///
    /// A missing object or a storage read failure returns `Err` naming the hash.
    /// Blob payloads are unparsed bytes, so a readable payload does not fail decode.
    fn load(hash: &ObjectHash) -> io::Result<Blob> {
        let storage = util::try_objects_storage()?;
        let blob_data = storage.get(hash).map_err(|err| {
            io::Error::other(format!(
                "Blob::load({hash}): failed to read object from storage: {err}"
            ))
        })?;
        Blob::from_bytes(&blob_data, *hash).map_err(|err| {
            io::Error::other(format!(
                "Blob::load({hash}): failed to decode blob bytes: {err:?}"
            ))
        })
    }

    /// Create a blob from a file
    /// - `path`: absolute  or relative path to current dir
    fn from_file(path: impl AsRef<Path>) -> Blob {
        let path = path.as_ref();
        let mut data = Vec::new();
        let file = fs::File::open(path).unwrap_or_else(|err| {
            panic!("Blob::from_file({}): open failed: {err}", path.display())
        });
        let mut reader = BufReader::new(file);
        reader.read_to_end(&mut data).unwrap_or_else(|err| {
            panic!("Blob::from_file({}): read failed: {err}", path.display())
        });
        Blob::from_content_bytes(data)
    }

    /// Create a blob from an LFS file
    /// - include: create a pointer file & copy the file to `.libra/lfs/objects`
    /// - `path`: absolute  or relative path to current dir
    fn from_lfs_file(path: impl AsRef<Path>) -> Blob {
        let path = path.as_ref();
        let (pointer, oid) = lfs::generate_pointer_file(path);
        tracing::debug!("\n{}", pointer);
        lfs::backup_lfs_file(path, &oid).unwrap_or_else(|err| {
            panic!(
                "Blob::from_lfs_file({}): backup to .libra/lfs/objects failed: {err}",
                path.display()
            )
        });
        Blob::from_content(&pointer)
    }

    fn save(&self) -> std::io::Result<ObjectHash> {
        let storage = util::objects_storage()?;
        let id = self.id;
        match storage.exist_checked(&id) {
            Ok(false) => {
                storage.put(&id, &self.data, self.get_type())?;
            }
            Ok(true) => {
                // A prior call may have stored the payload and then failed while
                // creating its durable index marker. Re-register existing content
                // so a normal retry cannot silently leave cloud sync incomplete.
                storage.ensure_existing_object_index(&id, self.data.len(), self.get_type())?;
            }
            Err(error) => return Err(std::io::Error::other(error.to_string())),
        }
        Ok(self.id)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use git_internal::internal::object::{tree::TreeItem, types::ObjectType};
    use serial_test::serial;

    use super::*;
    use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

    fn with_repo<T>(body: impl FnOnce(&Path) -> T) -> T {
        let tmp = tempfile::tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(setup_with_new_libra_in(tmp.path()));
        body(tmp.path())
    }

    fn plant_unindexed_pack(repo: &Path) {
        let pack_dir = repo.join(".libra/objects/pack");
        std::fs::create_dir_all(&pack_dir).expect("pack dir");
        std::fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");
    }

    fn parent_of(child: ObjectHash) -> Tree {
        Tree {
            id: ObjectHash::from_type_and_data(ObjectType::Tree, b"parent-tree"),
            tree_items: vec![TreeItem::new(TreeItemMode::Tree, child, "sub".into())],
        }
    }

    fn write_loose_garbage(repo: &Path, hash: &ObjectHash) {
        let hex = hash.to_string();
        let path = repo.join(".libra/objects").join(&hex[..2]).join(&hex[2..]);
        std::fs::create_dir_all(path.parent().expect("shard parent")).expect("shard");
        std::fs::write(&path, b"not-a-loose-object").expect("garbage loose object");
    }

    #[test]
    #[serial(cwd, env)]
    fn blob_save_storage_read_error_does_not_write() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(setup_with_new_libra_in(tmp.path()));
        let pack_dir = tmp.path().join(".libra/objects/pack");
        std::fs::create_dir_all(&pack_dir).expect("pack dir");
        std::fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");
        let blob = Blob::from_content("unread");
        let oid = blob.id.to_string();
        let loose = tmp
            .path()
            .join(".libra/objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        let error = blob
            .save()
            .expect_err("a storage read failure must not store the blob");
        assert!(!loose.exists(), "save must not write after a read error");
        assert!(
            error.to_string().contains("no complete index"),
            "unexpected error: {error}"
        );
    }

    #[test]
    #[serial(cwd, env)]
    fn tree_load_returns_io_result_on_storage_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let hash = ObjectHash::from_type_and_data(ObjectType::Tree, b"tree-storage-err");
            let error = Tree::load(&hash).expect_err("storage read must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(rendered.contains("Tree::load"), "{rendered}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn commit_load_returns_io_result_on_storage_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let hash = ObjectHash::from_type_and_data(ObjectType::Commit, b"commit-storage-err");
            let error = Commit::load(&hash).expect_err("storage read must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(rendered.contains("Commit::load"), "{rendered}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn blob_load_returns_io_result_on_storage_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let hash = ObjectHash::from_type_and_data(ObjectType::Blob, b"blob-storage-err");
            let error = Blob::load(&hash).expect_err("storage read must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(rendered.contains("Blob::load"), "{rendered}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn get_plain_items_propagates_subtree_load_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let child = ObjectHash::from_type_and_data(ObjectType::Tree, b"subtree-plain");
            let error = parent_of(child)
                .get_plain_items()
                .expect_err("subtree load must return Err");
            assert!(error.to_string().contains(&child.to_string()), "{error}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn get_plain_items_with_mode_propagates_subtree_load_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let child = ObjectHash::from_type_and_data(ObjectType::Tree, b"subtree-mode");
            let error = parent_of(child)
                .get_plain_items_with_mode()
                .expect_err("subtree load must return Err");
            assert!(error.to_string().contains(&child.to_string()), "{error}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn get_items_with_mode_propagates_subtree_load_err() {
        with_repo(|repo| {
            plant_unindexed_pack(repo);
            let child = ObjectHash::from_type_and_data(ObjectType::Tree, b"subtree-items");
            let error = parent_of(child)
                .get_items_with_mode()
                .expect_err("subtree load must return Err");
            assert!(error.to_string().contains(&child.to_string()), "{error}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn tree_load_invalid_bytes_returns_err_not_panic() {
        with_repo(|_repo| {
            let hash = ObjectHash::from_type_and_data(ObjectType::Tree, b"invalid-tree");
            crate::utils::util::try_objects_storage()
                .expect("storage")
                .put(&hash, b"not a tree", ObjectType::Tree)
                .expect("store invalid tree bytes");
            let error = Tree::load(&hash).expect_err("corrupt tree bytes must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(
                rendered.contains("failed to decode tree bytes"),
                "{rendered}"
            );
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn commit_load_invalid_bytes_returns_err_not_panic() {
        with_repo(|_repo| {
            let hash = ObjectHash::from_type_and_data(ObjectType::Commit, b"invalid-commit");
            crate::utils::util::try_objects_storage()
                .expect("storage")
                .put(&hash, b"not a commit", ObjectType::Commit)
                .expect("store invalid commit bytes");
            let error = Commit::load(&hash).expect_err("corrupt commit bytes must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(
                rendered.contains("failed to decode commit bytes"),
                "{rendered}"
            );
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn blob_load_invalid_bytes_returns_err_not_panic() {
        with_repo(|repo| {
            let hash = ObjectHash::from_type_and_data(ObjectType::Blob, b"invalid-blob");
            write_loose_garbage(repo, &hash);
            let error = Blob::load(&hash).expect_err("invalid blob bytes must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&hash.to_string()), "{rendered}");
            assert!(rendered.contains("Blob::load"), "{rendered}");
        });
    }

    #[test]
    #[serial(cwd, env)]
    fn get_items_with_mode_corrupt_subtree_returns_err() {
        with_repo(|_repo| {
            let child = ObjectHash::from_type_and_data(ObjectType::Tree, b"corrupt-subtree");
            crate::utils::util::try_objects_storage()
                .expect("storage")
                .put(&child, b"not-a-tree", ObjectType::Tree)
                .expect("store corrupt subtree");
            let error = parent_of(child)
                .get_items_with_mode()
                .expect_err("corrupt subtree must return Err");
            let rendered = error.to_string();
            assert!(rendered.contains(&child.to_string()), "{rendered}");
            assert!(
                rendered.contains("failed to decode tree bytes"),
                "{rendered}"
            );
        });
    }

    #[test]
    fn try_get_plain_items_with_storage_allows_dag_and_rejects_cycle() {
        let tmp = tempfile::tempdir().expect("tmp");
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("objects dir");
        let storage = ClientStorage::try_init_local(objects_dir).expect("local storage");

        // Shared leaf subtree referenced twice (valid DAG, must succeed).
        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, b"hello");
        let leaf_tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob_id,
            "file.txt".into(),
        )])
        .expect("leaf tree");
        let leaf_bytes = leaf_tree.to_data().expect("leaf bytes");
        storage
            .put(&leaf_tree.id, &leaf_bytes, ObjectType::Tree)
            .expect("put leaf tree");

        let dag_root = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Tree, leaf_tree.id, "dir_a".into()),
            TreeItem::new(TreeItemMode::Tree, leaf_tree.id, "dir_b".into()),
        ])
        .expect("dag root");
        let dag_items =
            try_get_plain_items_with_storage(&dag_root, &storage).expect("DAG must succeed");
        assert_eq!(dag_items.len(), 2);
        assert_eq!(dag_items[0].0, PathBuf::from("dir_a/file.txt"));
        assert_eq!(dag_items[1].0, PathBuf::from("dir_b/file.txt"));

        // Crafted self-referential tree (cycle): must fail closed without recursing forever.
        let cycle_id = ObjectHash::from_type_and_data(ObjectType::Tree, b"self-cycle-id");
        let cycle_tree = Tree {
            id: cycle_id,
            tree_items: vec![TreeItem::new(TreeItemMode::Tree, cycle_id, "loop".into())],
        };
        let cycle_bytes = cycle_tree.to_data().expect("cycle bytes");
        storage
            .put(&cycle_id, &cycle_bytes, ObjectType::Tree)
            .expect("put cycle tree");

        let err = try_get_plain_items_with_storage(&cycle_tree, &storage)
            .expect_err("cyclic tree must fail closed");
        assert!(
            err.to_string().contains("cycle detected"),
            "unexpected cycle error: {err}"
        );
    }

    #[test]
    fn try_get_plain_items_enforces_depth_and_entry_limits_iteratively() {
        let tmp = tempfile::tempdir().expect("tmp");
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("objects dir");
        let storage = ClientStorage::try_init_local(objects_dir).expect("local storage");

        // Build a linear chain of depth 12: root(0) -> d1(1) -> ... -> d12(12) -> leaf.txt.
        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, b"deep-leaf");
        let mut current = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob_id,
            "leaf.txt".into(),
        )])
        .expect("leaf tree");
        for level in (1..=12).rev() {
            let bytes = current.to_data().expect("tree bytes");
            storage
                .put(&current.id, &bytes, ObjectType::Tree)
                .expect("put tree");
            current = Tree::from_tree_items(vec![TreeItem::new(
                TreeItemMode::Tree,
                current.id,
                format!("d{level}"),
            )])
            .expect("parent tree");
        }
        let deep_root = current;

        // Exact depth boundary (12) succeeds.
        let mut cached = Some(storage.clone());
        let ok_items = try_get_plain_items_with_limits(&deep_root, &mut cached, 12, 100)
            .expect("exact depth boundary must succeed");
        assert_eq!(ok_items.len(), 1);
        assert_eq!(
            ok_items[0].0,
            PathBuf::from("d1/d2/d3/d4/d5/d6/d7/d8/d9/d10/d11/d12/leaf.txt")
        );

        // One below required depth fails closed with nesting depth error.
        let mut cached = Some(storage.clone());
        let depth_err = try_get_plain_items_with_limits(&deep_root, &mut cached, 11, 100)
            .expect_err("over-deep tree must fail closed");
        assert!(
            depth_err.to_string().contains("nesting depth exceeded"),
            "unexpected depth error: {depth_err}"
        );

        // Leaf entry limit: 3 leaves allowed at max_entries=3, rejected at max_entries=2.
        let wide_root = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Blob, blob_id, "a.txt".into()),
            TreeItem::new(TreeItemMode::Blob, blob_id, "b.txt".into()),
            TreeItem::new(TreeItemMode::Blob, blob_id, "c.txt".into()),
        ])
        .expect("wide tree");
        let mut cached = Some(storage.clone());
        assert_eq!(
            try_get_plain_items_with_limits(&wide_root, &mut cached, 16, 3)
                .expect("3 leaves at cap 3")
                .len(),
            3
        );
        let mut cached = Some(storage.clone());
        let entry_err = try_get_plain_items_with_limits(&wide_root, &mut cached, 16, 2)
            .expect_err("exceeding entry limit must fail closed");
        assert!(
            entry_err.to_string().contains("maximum entry limit"),
            "unexpected entry limit error: {entry_err}"
        );

        // Exponential binary DAG of trees with a single leaf: bounded by subtree/entry cap.
        let mut dag_node =
            Tree::from_tree_items(vec![TreeItem::new(TreeItemMode::Blob, blob_id, "x".into())])
                .expect("dag leaf");
        for _ in 0..8 {
            let bytes = dag_node.to_data().expect("dag bytes");
            storage
                .put(&dag_node.id, &bytes, ObjectType::Tree)
                .expect("put dag node");
            dag_node = Tree::from_tree_items(vec![
                TreeItem::new(TreeItemMode::Tree, dag_node.id, "l".into()),
                TreeItem::new(TreeItemMode::Tree, dag_node.id, "r".into()),
            ])
            .expect("dag branch");
        }
        let mut cached = Some(storage.clone());
        let dag_err = try_get_plain_items_with_limits(&dag_node, &mut cached, 64, 32)
            .expect_err("exponential DAG exceeding entry/subtree limit must fail closed");
        let dag_msg = dag_err.to_string();
        assert!(
            dag_msg.contains("maximum entry limit") || dag_msg.contains("maximum subtree limit"),
            "unexpected DAG bound error: {dag_msg}"
        );

        // Two-node mutual cycle (A -> B -> A) must fail closed with cycle detected.
        let id_a = ObjectHash::from_type_and_data(ObjectType::Tree, b"mutual-cycle-a");
        let id_b = ObjectHash::from_type_and_data(ObjectType::Tree, b"mutual-cycle-b");
        let tree_a = Tree {
            id: id_a,
            tree_items: vec![TreeItem::new(TreeItemMode::Tree, id_b, "to_b".into())],
        };
        let tree_b = Tree {
            id: id_b,
            tree_items: vec![TreeItem::new(TreeItemMode::Tree, id_a, "to_a".into())],
        };
        storage
            .put(&id_a, &tree_a.to_data().expect("a bytes"), ObjectType::Tree)
            .expect("put a");
        storage
            .put(&id_b, &tree_b.to_data().expect("b bytes"), ObjectType::Tree)
            .expect("put b");
        let cycle_err = try_get_plain_items_with_storage(&tree_a, &storage)
            .expect_err("mutual cycle must fail closed");
        assert!(
            cycle_err.to_string().contains("cycle detected"),
            "unexpected mutual cycle error: {cycle_err}"
        );
    }

    #[test]
    fn try_get_plain_items_rejects_non_component_tree_entry_names() {
        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, b"bad-tree-name");
        let assert_rejected = |bad: &str| {
            let tree = Tree::from_tree_items(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob_id,
                bad.to_string(),
            )])
            .expect("build tree with malformed name");
            let mut storage = None;
            let error = try_get_plain_items_with_limits(&tree, &mut storage, 16, 16)
                .expect_err("malformed tree entry name must fail closed");
            assert!(
                error.to_string().contains("unsafe entry name")
                    || error.to_string().contains("unsafe tree entry name"),
                "unexpected error for {bad:?}: {error}"
            );
        };
        for bad in ["", ".", "..", "dir/file"] {
            assert_rejected(bad);
        }
        #[cfg(windows)]
        for bad in [r"dir\file", r"\"] {
            assert_rejected(bad);
        }

        let assert_allowed = |good: &str| {
            let tree = Tree::from_tree_items(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob_id,
                good.to_string(),
            )])
            .expect("build tree with NTFS-only name");
            let mut storage = None;
            let items = try_get_plain_items_with_limits(&tree, &mut storage, 16, 16)
                .expect("non-structural tree entry name must be accepted");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].0.to_string_lossy(), good);
        };
        for good in [
            "README.md",
            ".gitignore",
            "a:b",
            "C:drive",
            "CON",
            "aux.txt",
            "LIBRA~1",
            "LIBRAI~1",
            ".libra",
            ".git",
            "foo.",
            "foo ",
        ] {
            assert_allowed(good);
        }
        #[cfg(not(windows))]
        for good in [r"dir\file", r"\"] {
            assert_allowed(good);
        }
    }

    #[test]
    fn try_get_plain_items_deep_chain_does_not_overflow_small_stack() {
        let tmp = tempfile::tempdir().expect("tmp");
        let objects_dir = tmp.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("objects dir");
        let storage = ClientStorage::try_init_local(objects_dir).expect("local storage");

        let blob_id = ObjectHash::from_type_and_data(ObjectType::Blob, b"stack-safe");
        let mut current = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            blob_id,
            "end.txt".into(),
        )])
        .expect("leaf");
        for level in 0..400 {
            let bytes = current.to_data().expect("tree bytes");
            storage
                .put(&current.id, &bytes, ObjectType::Tree)
                .expect("put tree");
            current = Tree::from_tree_items(vec![TreeItem::new(
                TreeItemMode::Tree,
                current.id,
                format!("n{level}"),
            )])
            .expect("parent");
        }

        // Run expansion on a constrained 256 KiB stack to confirm iterative DFS
        // does not grow the call stack linearly with tree depth.
        let handle = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(move || try_get_plain_items_with_storage(&current, &storage))
            .expect("spawn small-stack thread");
        let items = handle
            .join()
            .expect("small-stack thread must not overflow stack")
            .expect("depth 400 must succeed within MAX_TREE_DEPTH");
        assert_eq!(items.len(), 1);
        assert!(items[0].0.ends_with("end.txt"));
    }
}
