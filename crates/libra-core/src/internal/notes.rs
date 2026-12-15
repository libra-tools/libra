//! Notes operations: add, list, show, and remove notes attached to commits.
//!
//! Notes are stored as blobs in the object store with mappings persisted in the
//! SQLite `notes` table. Each row maps a (`notes_ref`, `object`) pair to a blob
//! hash. The default notes ref is `refs/notes/commits`.

use std::collections::BTreeMap;

use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        commit::Commit,
        signature::{Signature, SignatureType},
        tag::Tag as GitTag,
        tree::{Tree, TreeItem, TreeItemMode},
        types::ObjectType,
    },
};
use sea_orm::{ConnectionTrait, DbErr, Statement};

use crate::{internal::db::get_db_conn_instance, utils::util};

/// Default notes ref namespace.
pub const DEFAULT_NOTES_REF: &str = "refs/notes/commits";

/// Merge bookkeeping lives beside the worktree gitdir, like Git's
/// `NOTES_MERGE_*` files.
pub const NOTES_MERGE_WORKTREE: &str = "NOTES_MERGE_WORKTREE";
pub const NOTES_MERGE_STATE: &str = "NOTES_MERGE_STATE";
pub const NOTES_MERGE_LOCK: &str = "NOTES_MERGE_LOCK";
pub const NOTES_MERGE_COMMITTING: &str = "NOTES_MERGE_COMMITTING";

/// One conflict entry: the target-side value before the merge and the source
/// value the merge wanted to apply (both blob ids).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotesMergeConflictEntry {
    pub object: String,
    pub before: String,
    pub source: String,
}

/// One entry that is copied because the target ref has no note for the object.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotesMergeCopyEntry {
    pub object: String,
    pub source: String,
}

/// Versioned `NOTES_MERGE_STATE` payload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotesMergeState {
    pub version: u32,
    pub target_ref: String,
    pub source_ref: String,
    pub to_copy: Vec<NotesMergeCopyEntry>,
    pub conflicts: Vec<NotesMergeConflictEntry>,
}

impl NotesMergeState {
    pub const VERSION: u32 = 1;

    pub fn to_bytes(&self) -> Result<Vec<u8>, NotesError> {
        serde_json::to_vec_pretty(self).map_err(|error| NotesError::MergeStateIo {
            path: NOTES_MERGE_STATE.to_string(),
            detail: error.to_string(),
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NotesError> {
        serde_json::from_slice(bytes).map_err(|error| NotesError::MergeStateIo {
            path: NOTES_MERGE_STATE.to_string(),
            detail: error.to_string(),
        })
    }
}

/// Exclusive `NOTES_MERGE_LOCK`; removed on drop, including error paths.
pub struct NotesMergeLock {
    path: std::path::PathBuf,
}

impl NotesMergeLock {
    pub fn acquire() -> Result<Self, NotesError> {
        let path = merge_state_dir()?.join(NOTES_MERGE_LOCK);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok(Self { path }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(NotesError::MergeLocked(path.display().to_string()))
            }
            Err(error) => Err(NotesError::MergeStateIo {
                path: path.display().to_string(),
                detail: error.to_string(),
            }),
        }
    }
}

impl Drop for NotesMergeLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn merge_state_dir() -> Result<std::path::PathBuf, NotesError> {
    util::request_worktree_gitdir().map_err(|error| NotesError::MergeStateIo {
        path: "<worktree gitdir>".to_string(),
        detail: error.to_string(),
    })
}

/// Any leftover merge file blocks a new merge (Git's "in progress" contract).
pub fn ensure_no_merge_in_progress() -> Result<(), NotesError> {
    let dir = merge_state_dir()?;
    for name in [
        NOTES_MERGE_STATE,
        NOTES_MERGE_WORKTREE,
        NOTES_MERGE_COMMITTING,
    ] {
        if dir.join(name).exists() {
            return Err(NotesError::MergeInProgress);
        }
    }
    Ok(())
}

/// Materialize a manual conflict: the conflict worktree (exclusive), one
/// `<oid>` file per conflict, then the atomic versioned state file.
fn write_manual_conflict_state(
    target_ref: &str,
    source_ref: &str,
    to_copy: &[(String, String)],
    conflicts: &[(String, String, String)],
) -> Result<(), NotesError> {
    let dir = merge_state_dir()?;
    let worktree = dir.join(NOTES_MERGE_WORKTREE);
    std::fs::create_dir(&worktree).map_err(|error| NotesError::MergeStateIo {
        path: worktree.display().to_string(),
        detail: error.to_string(),
    })?;
    for (object, before, source) in conflicts {
        let body = conflict_marker_body(target_ref, before, source_ref, source)?;
        let path = worktree.join(object);
        std::fs::write(&path, body).map_err(|error| NotesError::MergeStateIo {
            path: path.display().to_string(),
            detail: error.to_string(),
        })?;
    }
    let state = NotesMergeState {
        version: NotesMergeState::VERSION,
        target_ref: target_ref.to_string(),
        source_ref: source_ref.to_string(),
        to_copy: to_copy
            .iter()
            .map(|(object, source)| NotesMergeCopyEntry {
                object: object.clone(),
                source: source.clone(),
            })
            .collect(),
        conflicts: conflicts
            .iter()
            .map(|(object, before, source)| NotesMergeConflictEntry {
                object: object.clone(),
                before: before.clone(),
                source: source.clone(),
            })
            .collect(),
    };
    let path = dir.join(NOTES_MERGE_STATE);
    crate::utils::atomic_write::write_atomic(&path, &state.to_bytes()?, true).map_err(|error| {
        NotesError::MergeStateIo {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    })
}

fn conflict_marker_body(
    target_ref: &str,
    before_blob: &str,
    source_ref: &str,
    source_blob: &str,
) -> Result<String, NotesError> {
    let ensure_newline = |text: String| {
        if text.ends_with('\n') {
            text
        } else {
            format!("{text}\n")
        }
    };
    let before = ensure_newline(load_blob_text(before_blob)?);
    let source = ensure_newline(load_blob_text(source_blob)?);
    Ok(format!(
        "<<<<<<< {target_ref}\n{before}=======\n{source}>>>>>>> {source_ref}\n"
    ))
}

/// `notes merge --abort` / `--quit`: discard the merge state without touching
/// the `notes` table. Any subset of the three paths is removed.
pub async fn abort_merge() -> Result<(), NotesError> {
    let _lock = NotesMergeLock::acquire()?;
    let dir = merge_state_dir()?;
    let paths = [
        dir.join(NOTES_MERGE_STATE),
        dir.join(NOTES_MERGE_WORKTREE),
        dir.join(NOTES_MERGE_COMMITTING),
    ];
    if !paths.iter().any(|path| path.exists()) {
        return Err(NotesError::MergeInProgress);
    }
    for path in &paths {
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// Outcome of `notes merge --commit`.
#[derive(Debug, Clone)]
pub struct CommitMergeResult {
    pub notes_ref: String,
    pub source_ref: String,
    pub applied: usize,
    pub skipped: usize,
}

/// Apply a materialized manual merge (`notes merge --commit`).
///
/// All row checks happen before any write, the Git notes tree and commit
/// objects are persisted BEFORE mutating any database state or creating the
/// commit-in-progress marker, and the `notes` table rows plus `refs/notes/*`
/// update commit in one atomic transaction on both SQLite and Redb.
pub async fn commit_merge() -> Result<CommitMergeResult, NotesError> {
    let _lock = NotesMergeLock::acquire()?;
    let dir = merge_state_dir()?;
    let state_path = dir.join(NOTES_MERGE_STATE);
    let bytes = match std::fs::read(&state_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(NotesError::MergeInProgress);
        }
        Err(error) => {
            return Err(NotesError::MergeStateIo {
                path: state_path.display().to_string(),
                detail: error.to_string(),
            });
        }
    };
    let state = NotesMergeState::from_bytes(&bytes)
        .map_err(|error| NotesError::MergeStateCorrupt(error.to_string()))?;
    let worktree = dir.join(NOTES_MERGE_WORKTREE);

    // Resolved value per conflict: the worktree file, or the target-side value
    // when the file was deleted (Git keeps `ours`).
    let mut targets: Vec<(String, String, String)> = Vec::new(); // (object, before, target)
    for conflict in &state.conflicts {
        let path = worktree.join(&conflict.object);
        let target = match std::fs::read(&path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|error| NotesError::MergeStateIo {
                    path: path.display().to_string(),
                    detail: error.to_string(),
                })?;
                store_blob_text(&text)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => conflict.before.clone(),
            Err(error) => {
                return Err(NotesError::MergeStateIo {
                    path: path.display().to_string(),
                    detail: error.to_string(),
                });
            }
        };
        targets.push((conflict.object.clone(), conflict.before.clone(), target));
    }

    let marker = dir.join(NOTES_MERGE_COMMITTING);
    let current_map = load_notes_map(&state.target_ref).await?;

    // A pre-existing marker means the previous commit crashed before or after
    // its transaction. Retry CONFIRMS only (never replays): every row must
    // already hold its target value, in which case the three state paths are
    // cleaned up; otherwise fail closed and keep everything so the user can
    // `--abort` and merge again (`PM-38`).
    if marker.exists() {
        for (object, _before, target) in &targets {
            if current_map.get(object).map(String::as_str) != Some(target.as_str()) {
                return Err(NotesError::MergeRaced {
                    object: object.clone(),
                });
            }
        }
        for copy in &state.to_copy {
            if current_map.get(&copy.object).map(String::as_str) != Some(copy.source.as_str()) {
                return Err(NotesError::MergeRaced {
                    object: copy.object.clone(),
                });
            }
        }
        let skipped = targets.len() + state.to_copy.len();
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_dir_all(&worktree);
        let _ = std::fs::remove_file(&marker);
        return Ok(CommitMergeResult {
            notes_ref: state.target_ref,
            source_ref: state.source_ref,
            applied: 0,
            skipped,
        });
    }

    // Verify preconditions against the current snapshot and build the CAS ops
    // plus post-merge notes map BEFORE persisting Git objects or touching DB.
    let mut ops: Vec<crate::storage::UpdateRefNoteOp> = Vec::new();
    let mut post_map = current_map.clone();
    let mut skipped = 0usize;

    for (object, before, target) in &targets {
        let current = current_map.get(object).map(String::as_str);
        if current == Some(target.as_str()) {
            skipped += 1;
        } else if current == Some(before.as_str()) {
            if before == target {
                skipped += 1;
            } else {
                ops.push(crate::storage::UpdateRefNoteOp::UpdateIfMatches {
                    object: object.clone(),
                    expected_blob: before.clone(),
                    new_blob: target.clone(),
                });
                post_map.insert(object.clone(), target.clone());
            }
        } else {
            return Err(NotesError::MergeRaced {
                object: object.clone(),
            });
        }
    }
    for copy in &state.to_copy {
        match current_map.get(&copy.object).map(String::as_str) {
            None => {
                ops.push(crate::storage::UpdateRefNoteOp::InsertIfAbsent {
                    object: copy.object.clone(),
                    blob: copy.source.clone(),
                });
                post_map.insert(copy.object.clone(), copy.source.clone());
            }
            Some(cur) if cur == copy.source.as_str() => {
                skipped += 1;
            }
            Some(_) => {
                return Err(NotesError::MergeRaced {
                    object: copy.object.clone(),
                });
            }
        }
    }

    let applied = ops.len();

    // Persist the Git notes Tree + Commit objects FIRST (propagating any
    // object-store failure before creating the committing marker or mutating
    // the database).
    let materialized = if applied > 0 {
        Some(build_and_persist_notes_commit(&state.target_ref, &post_map, "merge").await?)
    } else {
        None
    };

    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
    {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(NotesError::MergeInProgress);
        }
        Err(error) => {
            return Err(NotesError::MergeStateIo {
                path: marker.display().to_string(),
                detail: error.to_string(),
            });
        }
    }

    if let Some((commit_oid, prev_oid)) = materialized {
        match commit_notes_and_ref_atomic(
            &state.target_ref,
            commit_oid,
            prev_oid,
            ops,
            false,
            "merge",
        )
        .await
        {
            Ok(crate::storage::UpdateRefBatchOutcome::Applied(_)) => {}
            Ok(crate::storage::UpdateRefBatchOutcome::Rejected {
                rejection: crate::storage::UpdateRefBatchRejection::NotesConflict { object, .. },
                ..
            }) => {
                let _ = std::fs::remove_file(&marker);
                return Err(NotesError::MergeRaced { object });
            }
            Ok(crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. }) => {
                let _ = std::fs::remove_file(&marker);
                return Err(NotesError::MergeRaced {
                    object: format!("{}: {rejection:?}", state.target_ref),
                });
            }
            Err(err) => {
                let _ = std::fs::remove_file(&marker);
                return Err(err);
            }
        }
    }

    // Cleanup order from ADR-PM-02: state, worktree, marker.
    let _ = std::fs::remove_file(&state_path);
    let _ = std::fs::remove_dir_all(&worktree);
    let _ = std::fs::remove_file(&marker);

    Ok(CommitMergeResult {
        notes_ref: state.target_ref,
        source_ref: state.source_ref,
        applied,
        skipped,
    })
}

/// Normalize a user-supplied `--ref` value matching Git's `expand_notes_ref`:
/// - `refs/notes/...` passes through unchanged;
/// - `notes/...` expands to `refs/notes/...`;
/// - any other non-empty string (including `review` or `refs/heads/main`)
///   expands to `refs/notes/<raw>` (`CSN-14` / `TC-2062`).
pub fn normalize_notes_ref(raw: &str) -> Result<String, NotesError> {
    if raw.is_empty() {
        return Err(NotesError::InvalidNotesRef(raw.to_string()));
    }
    if raw.starts_with("refs/notes/") {
        return Ok(raw.to_string());
    }
    if raw.starts_with("notes/") {
        return Ok(format!("refs/{raw}"));
    }
    Ok(format!("refs/notes/{raw}"))
}

/// Validates that a notes ref starts with `refs/notes/` and is a valid Git refname.
pub fn validate_notes_ref(notes_ref: &str) -> Result<(), NotesError> {
    if let Some(rest) = notes_ref.strip_prefix("refs/notes/")
        && !rest.is_empty()
        && util::is_valid_refname(notes_ref)
    {
        Ok(())
    } else {
        Err(NotesError::InvalidNotesRef(notes_ref.to_string()))
    }
}

/// Returns `true` if `raw` looks like a revision/tree-ish/reflog expression
/// rather than a plain writable notes ref name (e.g. `commits^{tree}`, `commits@{1}`).
pub fn is_treeish_or_reflog_notes_spec(raw: &str) -> bool {
    if raw.contains("^{") || raw.contains("@{") || raw.contains('~') || raw.contains('^') {
        return true;
    }
    match normalize_notes_ref(raw) {
        Ok(expanded) => validate_notes_ref(&expanded).is_err(),
        Err(_) => true,
    }
}

/// Extract all `(annotated_object_oid, note_blob_oid)` entries from a notes tree,
/// supporting both flat `<oid>` blob entries and Git fanout `xx/yy...` subtrees.
fn collect_notes_from_tree(
    storage: &crate::utils::client_storage::ClientStorage,
    tree_id: &ObjectHash,
    prefix: &str,
    expected_hex_len: usize,
    out: &mut BTreeMap<String, String>,
) -> Result<(), NotesError> {
    let raw = storage.get(tree_id).map_err(|e| {
        NotesError::ResolveFailed(format!("failed to load notes tree {tree_id}: {e}"))
    })?;
    let tree = Tree::from_bytes(&raw, *tree_id).map_err(|e| {
        NotesError::ResolveFailed(format!("failed to parse notes tree {tree_id}: {e}"))
    })?;
    for item in tree.tree_items {
        let joined = format!("{prefix}{}", item.name);
        match item.mode {
            TreeItemMode::Tree
                if item.name.bytes().all(|b| b.is_ascii_hexdigit())
                    && joined.len() < expected_hex_len =>
            {
                collect_notes_from_tree(storage, &item.id, &joined, expected_hex_len, out)?;
            }
            TreeItemMode::Blob | TreeItemMode::BlobExecutable
                if joined.len() == expected_hex_len
                    && joined.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                out.insert(joined.to_ascii_lowercase(), item.id.to_string());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Peel an object OID (commit, tag, or tree) to its root `Tree` OID.
fn peel_object_to_tree(
    storage: &crate::utils::client_storage::ClientStorage,
    start: ObjectHash,
) -> Result<Option<ObjectHash>, NotesError> {
    let mut cur = start;
    for _ in 0..32 {
        let obj_type = storage
            .get_object_type_streaming(&cur, u64::MAX)
            .map_err(|e| {
                NotesError::ResolveFailed(format!("failed to inspect notes object {cur}: {e}"))
            })?;
        match obj_type {
            ObjectType::Tree => return Ok(Some(cur)),
            ObjectType::Commit => {
                let raw = storage.get(&cur).map_err(|e| {
                    NotesError::ResolveFailed(format!("failed to load notes commit {cur}: {e}"))
                })?;
                let commit = Commit::from_bytes(&raw, cur).map_err(|e| {
                    NotesError::ResolveFailed(format!("failed to parse notes commit {cur}: {e}"))
                })?;
                return Ok(Some(commit.tree_id));
            }
            ObjectType::Tag => {
                let raw = storage.get(&cur).map_err(|e| {
                    NotesError::ResolveFailed(format!("failed to load notes tag {cur}: {e}"))
                })?;
                let tag = GitTag::from_bytes(&raw, cur).map_err(|e| {
                    NotesError::ResolveFailed(format!("failed to parse notes tag {cur}: {e}"))
                })?;
                cur = tag.object_hash;
            }
            _ => return Ok(None),
        }
    }
    Err(NotesError::ResolveFailed(format!(
        "tag peel depth exceeded while resolving notes tree {start}"
    )))
}

/// Resolve a notes tree-ish/reflog spec (e.g. `commits^{tree}`, `commits@{1}`,
/// `refs/notes/commits^{tree}`, `<tree-oid>`) and extract its `(object -> blob)` map.
async fn load_notes_map_from_treeish(
    raw_spec: &str,
) -> Result<BTreeMap<String, String>, NotesError> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(expanded) = normalize_notes_ref(raw_spec) {
        candidates.push(expanded);
    }
    if !candidates.iter().any(|c| c == raw_spec) {
        candidates.push(raw_spec.to_string());
    }

    let mut resolved_oid = None;
    let mut last_err = None;
    for candidate in &candidates {
        match util::resolve_object_spec_typed(candidate).await {
            Ok(oid) => {
                resolved_oid = Some(oid);
                break;
            }
            Err(err) => {
                last_err = Some(err.to_string());
            }
        }
    }
    let Some(oid) = resolved_oid else {
        return Err(NotesError::InvalidNotesRef(format!(
            "{raw_spec} ({})",
            last_err.unwrap_or_else(|| "not a valid notes tree-ish".to_string())
        )));
    };
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    let Some(tree_id) = peel_object_to_tree(&storage, oid)? else {
        return Err(NotesError::InvalidNotesRef(format!(
            "object '{raw_spec}' is not a notes tree-ish"
        )));
    };
    let expected_hex_len = git_internal::hash::get_hash_kind().hex_len();
    let mut map = BTreeMap::new();
    collect_notes_from_tree(&storage, &tree_id, "", expected_hex_len, &mut map)?;
    Ok(map)
}

/// Read-only `notes list` against a tree-ish or reflog expression (`CSN-14` / `TC-2059`).
pub async fn list_from_treeish(
    raw_spec: &str,
    object: Option<&str>,
) -> Result<Vec<NoteEntry>, NotesError> {
    let map = load_notes_map_from_treeish(raw_spec).await?;
    if let Some(obj) = object {
        let obj_str = resolve_object(Some(obj)).await?.to_string();
        let note_hash = map.get(&obj_str).cloned();
        Ok(vec![NoteEntry {
            note_hash,
            annotated_object: obj_str,
        }])
    } else {
        Ok(map
            .into_iter()
            .map(|(annotated_object, note_hash)| NoteEntry {
                note_hash: Some(note_hash),
                annotated_object,
            })
            .collect())
    }
}

/// Read-only `notes show` (byte-exact) against a tree-ish or reflog expression (`CSN-14` / `TC-2059`).
pub async fn show_bytes_from_treeish(
    raw_spec: &str,
    object: Option<&str>,
) -> Result<(String, String, Vec<u8>), NotesError> {
    let obj_hash = resolve_object(object).await?;
    let obj_str = obj_hash.to_string();
    let map = load_notes_map_from_treeish(raw_spec).await?;
    let blob_hash = map
        .get(&obj_str)
        .cloned()
        .ok_or_else(|| NotesError::NotFound {
            notes_ref: raw_spec.to_string(),
            object: obj_str.clone(),
        })?;
    let blob_hash_parsed = crate::internal::object_format::parse_repo_oid(&blob_hash)
        .map_err(|e| NotesError::InvalidObject(blob_hash.clone(), e.to_string()))?;
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    let data = storage.get(&blob_hash_parsed).map_err(|e| {
        NotesError::InvalidObject(blob_hash.clone(), format!("failed to read blob: {e}"))
    })?;
    Ok((obj_str, blob_hash, data))
}

async fn load_notes_map(notes_ref: &str) -> Result<BTreeMap<String, String>, NotesError> {
    let entries = list(notes_ref, None).await?;
    let mut map = BTreeMap::new();
    for entry in entries {
        if let Some(blob) = entry.note_hash {
            map.insert(entry.annotated_object, blob);
        }
    }
    Ok(map)
}

async fn apply_notes_batch_atomic(
    req: &crate::storage::UpdateRefBatchRequest,
) -> Result<crate::storage::UpdateRefBatchOutcome, NotesError> {
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
    match backend {
        crate::storage::StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db = get_db_conn_instance().await;
                let store = crate::storage::SqliteGitStore::from_connection(db, false);
                crate::storage::GitStore::apply_update_ref_batch_atomic(&store, req)
                    .await
                    .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(NotesError::from(DbErr::Custom(
                    "SQLite backend is not enabled in this build".to_string(),
                )))
            }
        }
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
            store
                .apply_update_ref_batch_atomic(req)
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))
        }
    }
}

/// Persist the Git-compatible notes `Tree` + parent-chained `Commit` objects
/// for `entries` into the repository object database BEFORE mutating any DB
/// rows. Returns `(new_commit_oid, previous_notes_ref_oid)`.
async fn build_and_persist_notes_commit(
    notes_ref: &str,
    entries: &BTreeMap<String, String>,
    action_msg: &str,
) -> Result<(ObjectHash, Option<ObjectHash>), NotesError> {
    validate_notes_ref(notes_ref)?;
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;

    let mut tree_items: Vec<TreeItem> = Vec::with_capacity(entries.len());
    for (annotated_object, blob_hex) in entries {
        let blob_oid = crate::internal::object_format::parse_repo_oid(blob_hex)
            .map_err(|e| NotesError::InvalidObject(blob_hex.clone(), e.to_string()))?;
        tree_items.push(TreeItem::new(
            TreeItemMode::Blob,
            blob_oid,
            annotated_object.clone(),
        ));
    }
    let tree_id = if tree_items.is_empty() {
        let empty_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        storage
            .put(&empty_id, &[], ObjectType::Tree)
            .map_err(NotesError::StoreBlobFailed)?;
        empty_id
    } else {
        crate::utils::tree::sort_tree_items_for_git(&mut tree_items);
        let tree = Tree::from_tree_items(tree_items)
            .map_err(|e| NotesError::ResolveFailed(format!("failed to build notes tree: {e}")))?;
        let tree_data = tree
            .to_data()
            .map_err(|e| NotesError::ResolveFailed(format!("failed to encode notes tree: {e}")))?;
        storage
            .put(&tree.id, &tree_data, ObjectType::Tree)
            .map_err(NotesError::StoreBlobFailed)?;
        tree.id
    };

    let prev_oid = crate::internal::branch::Branch::find_generic_ref_result(notes_ref)
        .await
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
    let mut parents: Vec<ObjectHash> = Vec::new();
    if let Some(prev) = prev_oid
        && matches!(
            storage.get_object_type_streaming(&prev, u64::MAX),
            Ok(ObjectType::Commit)
        )
    {
        parents.push(prev);
    }

    let name = crate::internal::config::ConfigKv::get("user.name")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Libra".to_string());
    let email = crate::internal::config::ConfigKv::get("user.email")
        .await
        .ok()
        .flatten()
        .map(|e| e.value)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "libra@example.com".to_string());
    let author = Signature::new(SignatureType::Author, name.clone(), email.clone());
    let committer = Signature::new(SignatureType::Committer, name, email);
    let commit = Commit::new(
        author,
        committer,
        tree_id,
        parents,
        &format!("Notes added by 'libra notes {action_msg}'\n"),
    );
    let commit_data = commit
        .to_data()
        .map_err(|e| NotesError::ResolveFailed(format!("failed to encode notes commit: {e}")))?;
    storage
        .put(&commit.id, &commit_data, ObjectType::Commit)
        .map_err(NotesError::StoreBlobFailed)?;

    Ok((commit.id, prev_oid))
}

async fn commit_notes_and_ref_atomic(
    notes_ref: &str,
    new_commit_oid: ObjectHash,
    expected_ref_oid: Option<ObjectHash>,
    ops: Vec<crate::storage::UpdateRefNoteOp>,
    best_effort_deletes: bool,
    action_msg: &str,
) -> Result<crate::storage::UpdateRefBatchOutcome, NotesError> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let expected = Some(match expected_ref_oid {
        Some(prev) => crate::storage::UpdateRefExpected::Exact(prev.to_string()),
        None => crate::storage::UpdateRefExpected::MustNotExist,
    });
    let notes_sync = if ops.is_empty() {
        Vec::new()
    } else {
        vec![crate::storage::UpdateRefNotesSync::CasBatch {
            notes_ref: notes_ref.to_string(),
            ops,
            best_effort_deletes,
        }]
    };
    let req = crate::storage::UpdateRefBatchRequest {
        worktree_id: None,
        hash_kind,
        reflog_meta: crate::storage::UpdateRefLogMeta {
            committer_name: None,
            committer_email: None,
            timestamp: chrono::Utc::now().timestamp(),
            action: "notes".to_string(),
            message: format!("notes: {action_msg}"),
        },
        commands: vec![crate::storage::UpdateRefBatchCommand {
            target: crate::storage::UpdateRefBatchTarget::Generic {
                name: notes_ref.to_string(),
            },
            op: crate::storage::UpdateRefBatchOp::Update {
                new_oid: new_commit_oid.to_string(),
                expected,
            },
            no_deref: false,
        }],
        notes_sync,
    };
    apply_notes_batch_atomic(&req).await
}

/// Materialize the current `notes` table rows for `notes_ref` as a Git-compatible
/// notes `Tree` + parent-chained `Commit` object, updating generic ref `notes_ref`
/// and recording a reflog entry on both SQLite and Redb (`CSN-14` / `DEFER-PM-08`).
pub async fn materialize_notes_ref_commit(
    notes_ref: &str,
    action_msg: &str,
) -> Result<ObjectHash, NotesError> {
    validate_notes_ref(notes_ref)?;
    let entries = load_notes_map(notes_ref).await?;
    let (commit_oid, prev_oid) =
        build_and_persist_notes_commit(notes_ref, &entries, action_msg).await?;
    match commit_notes_and_ref_atomic(
        notes_ref,
        commit_oid,
        prev_oid,
        Vec::new(),
        false,
        action_msg,
    )
    .await?
    {
        crate::storage::UpdateRefBatchOutcome::Applied(_) => Ok(commit_oid),
        crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
            Err(NotesError::from(DbErr::Custom(format!(
                "failed to update notes ref '{notes_ref}': {rejection:?}"
            ))))
        }
    }
}

/// Extract the `(annotated_object -> note_blob)` map from an optional Git
/// notes commit/tree/tag target OID (`RBT-02` / `TC-2064`, `TC-2065`).
///
/// Called BEFORE opening any ref-update transaction so missing or corrupt
/// notes trees fail cleanly without partially committing the reference update.
pub fn extract_notes_map_from_ref_target(
    target_oid: Option<ObjectHash>,
) -> Result<BTreeMap<String, String>, NotesError> {
    match target_oid {
        Some(oid) => {
            let storage = crate::utils::client_storage::ClientStorage::try_init(
                crate::utils::path::objects(),
            )?;
            let mut map = BTreeMap::new();
            if let Some(tree_id) = peel_object_to_tree(&storage, oid)? {
                let expected_hex_len = git_internal::hash::get_hash_kind().hex_len();
                collect_notes_from_tree(&storage, &tree_id, "", expected_hex_len, &mut map)?;
            }
            Ok(map)
        }
        None => Ok(BTreeMap::new()),
    }
}

/// Synchronize the `notes` DB table for `notes_ref` from a ref target updated by
/// `libra update-ref refs/notes/*` (`RBT-02` / `TC-2064`, `TC-2065`).
pub async fn sync_notes_table_from_ref_target(
    notes_ref: &str,
    target_oid: Option<ObjectHash>,
) -> Result<(), NotesError> {
    validate_notes_ref(notes_ref)?;
    let extracted = extract_notes_map_from_ref_target(target_oid)?;
    let req = crate::storage::UpdateRefBatchRequest {
        worktree_id: None,
        hash_kind: git_internal::hash::get_hash_kind(),
        reflog_meta: crate::storage::UpdateRefLogMeta {
            committer_name: None,
            committer_email: None,
            timestamp: chrono::Utc::now().timestamp(),
            action: "notes".to_string(),
            message: "notes: sync".to_string(),
        },
        commands: Vec::new(),
        notes_sync: vec![crate::storage::UpdateRefNotesSync::ReplaceAll {
            notes_ref: notes_ref.to_string(),
            entries: extracted,
        }],
    };
    match apply_notes_batch_atomic(&req).await? {
        crate::storage::UpdateRefBatchOutcome::Applied(_) => Ok(()),
        crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
            Err(NotesError::from(DbErr::Custom(format!(
                "failed to sync notes table for '{notes_ref}': {rejection:?}"
            ))))
        }
    }
}

/// List all distinct `refs/notes/*` namespaces present in the `notes` table.
pub async fn list_all_notes_refs() -> Result<Vec<String>, NotesError> {
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
            let all = store
                .list_all_notes()
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
            let mut refs: Vec<String> = all.into_iter().map(|r| r.notes_ref).collect();
            refs.sort();
            refs.dedup();
            Ok(refs)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let rows = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT DISTINCT notes_ref FROM notes ORDER BY notes_ref ASC".to_string(),
                ))
                .await?;
            let mut refs = Vec::with_capacity(rows.len());
            for row in rows {
                if let Ok(r) = row.try_get::<String>("", "notes_ref") {
                    refs.push(r);
                }
            }
            Ok(refs)
        }
    }
}

/// The result of adding a note.
#[derive(Debug, Clone)]
pub struct AddNoteResult {
    pub notes_ref: String,
    pub object: String,
    pub note_hash: String,
}

/// A note entry returned from listing.
///
/// When listing by a specific object that has no note, `note_hash` is `None`.
#[derive(Debug, Clone)]
pub struct NoteEntry {
    pub note_hash: Option<String>,
    pub annotated_object: String,
}

/// Errors that can occur during note operations.
#[derive(Debug, thiserror::Error)]
pub enum NotesError {
    #[error("notes ref must start with 'refs/notes/': {0}")]
    InvalidNotesRef(String),

    #[error("note already exists for object '{object}' in {notes_ref}")]
    AlreadyExists { notes_ref: String, object: String },

    #[error("no note found for object '{object}' in {notes_ref}")]
    NotFound { notes_ref: String, object: String },

    #[error("invalid object reference '{0}': {1}")]
    InvalidObject(String, String),

    #[error("HEAD does not point to a commit")]
    HeadUnborn,

    #[error("failed to query notes: {0}")]
    QueryFailed(#[from] DbErr),

    #[error("failed to resolve object: {0}")]
    ResolveFailed(String),

    #[error("failed to store blob: {0}")]
    StoreBlobFailed(#[source] std::io::Error),

    #[error("notes merge conflict for {} object(s) in {notes_ref}: {}", objects.len(), objects.join(", "))]
    MergeConflict {
        notes_ref: String,
        objects: Vec<String>,
    },

    #[error(
        "unsupported notes merge strategy '{0}' (expected manual, ours, theirs, union, or cat_sort_uniq)"
    )]
    UnsupportedStrategy(String),

    #[error("note for '{object}' changed concurrently during merge; re-run the merge")]
    MergeRaced { object: String },
    #[error(
        "a notes merge is already in progress; resolve it or run 'libra notes merge --abort' first"
    )]
    MergeInProgress,

    #[error(
        "another notes merge holds the lock at {0}; confirm no notes merge is running and delete that file"
    )]
    MergeLocked(String),

    #[error("failed to access notes merge state at {path}: {detail}")]
    MergeStateIo { path: String, detail: String },
    #[error("the notes merge state is corrupt: {0}")]
    MergeStateCorrupt(String),
}

impl From<std::io::Error> for NotesError {
    fn from(error: std::io::Error) -> Self {
        NotesError::StoreBlobFailed(error)
    }
}

/// Conflict-resolution strategy for `notes merge`. `Manual` (Git's default)
/// aborts on a conflicting note since Libra has no NOTES_MERGE worktree; the
/// others resolve automatically per object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteMergeStrategy {
    /// Abort the merge if any object has a differing note on both sides.
    Manual,
    /// Keep the current note on conflict.
    Ours,
    /// Take the other ref's note on conflict.
    Theirs,
    /// Concatenate both note contents.
    Union,
    /// Concatenate, sort, and de-duplicate the combined lines.
    CatSortUniq,
}

impl NoteMergeStrategy {
    /// Parse a `--strategy` value; `None` defaults to [`NoteMergeStrategy::Manual`].
    pub fn parse(value: Option<&str>) -> Result<Self, NotesError> {
        match value {
            None | Some("manual") => Ok(Self::Manual),
            Some("ours") => Ok(Self::Ours),
            Some("theirs") => Ok(Self::Theirs),
            Some("union") => Ok(Self::Union),
            Some("cat_sort_uniq") => Ok(Self::CatSortUniq),
            Some(other) => Err(NotesError::UnsupportedStrategy(other.to_string())),
        }
    }
}

/// Outcome of [`merge`].
#[derive(Debug, Clone)]
pub struct MergeNotesResult {
    pub notes_ref: String,
    pub other_ref: String,
    /// Notes copied (object new to the current ref) or conflict-resolved.
    pub merged: usize,
    /// Objects whose note was already identical (nothing to do).
    pub skipped: usize,
    /// Objects whose conflict was resolved by the chosen strategy.
    pub resolved_conflicts: Vec<String>,
}

/// Resolve an optional object string to a commit [`ObjectHash`].
///
/// When `object` is `None`, resolves HEAD. When `Some(s)`, delegates to
/// [`util::get_commit_base`].
pub async fn resolve_object(object: Option<&str>) -> Result<ObjectHash, NotesError> {
    match object {
        Some(s) if !s.is_empty() => resolve_ref(s).await,
        _ => resolve_head().await,
    }
}

async fn resolve_head() -> Result<ObjectHash, NotesError> {
    match crate::internal::head::Head::current_commit_result().await {
        Ok(Some(hash)) => Ok(hash),
        Ok(None) => Err(NotesError::HeadUnborn),
        Err(e) => Err(NotesError::InvalidObject("HEAD".to_string(), e.to_string())),
    }
}

async fn resolve_ref(s: &str) -> Result<ObjectHash, NotesError> {
    // When resolving HEAD explicitly, check for unborn HEAD via the Head API
    // so we surface the correct HeadUnborn error instead of a generic invalid-object.
    if s == "HEAD" {
        match crate::internal::head::Head::current_commit_result().await {
            Ok(Some(hash)) => return Ok(hash),
            Ok(None) => return Err(NotesError::HeadUnborn),
            Err(e) => return Err(NotesError::InvalidObject("HEAD".to_string(), e.to_string())),
        }
    }
    util::get_commit_base(s)
        .await
        .map_err(|e| NotesError::InvalidObject(s.to_string(), e))
}

/// Add a note directly against a [`crate::storage::GitStore`].
pub async fn add_with_store(
    store: &dyn crate::storage::GitStore,
    notes_ref: &str,
    object_str: &str,
    note_hash: &str,
    force: bool,
) -> Result<AddNoteResult, NotesError> {
    validate_notes_ref(notes_ref)?;
    let outcome = store
        .put_note(notes_ref, object_str, note_hash, force)
        .await
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
    match outcome {
        crate::storage::NoteWriteOutcome::AlreadyExists { .. } => Err(NotesError::AlreadyExists {
            notes_ref: notes_ref.to_string(),
            object: object_str.to_string(),
        }),
        _ => Ok(AddNoteResult {
            notes_ref: notes_ref.to_string(),
            object: object_str.to_string(),
            note_hash: note_hash.to_string(),
        }),
    }
}

/// List notes directly from a [`crate::storage::GitStore`].
pub async fn list_with_store(
    store: &dyn crate::storage::GitStore,
    notes_ref: &str,
    object_str: Option<&str>,
) -> Result<Vec<NoteEntry>, NotesError> {
    validate_notes_ref(notes_ref)?;
    if let Some(obj) = object_str {
        let note = store
            .get_note(notes_ref, obj)
            .await
            .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
        match note {
            Some(rec) => Ok(vec![NoteEntry {
                note_hash: Some(rec.blob),
                annotated_object: rec.object,
            }]),
            None => Ok(vec![NoteEntry {
                note_hash: None,
                annotated_object: obj.to_string(),
            }]),
        }
    } else {
        let notes = store
            .list_notes(notes_ref)
            .await
            .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
        Ok(notes
            .into_iter()
            .map(|rec| NoteEntry {
                note_hash: Some(rec.blob),
                annotated_object: rec.object,
            })
            .collect())
    }
}

/// Remove a note directly from a [`crate::storage::GitStore`].
pub async fn remove_with_store(
    store: &dyn crate::storage::GitStore,
    notes_ref: &str,
    object_str: &str,
) -> Result<String, NotesError> {
    validate_notes_ref(notes_ref)?;
    let existing = store
        .get_note(notes_ref, object_str)
        .await
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?
        .ok_or_else(|| NotesError::NotFound {
            notes_ref: notes_ref.to_string(),
            object: object_str.to_string(),
        })?;
    let removed = store
        .remove_note_cas(notes_ref, object_str, Some(&existing.blob))
        .await
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
    if !removed {
        return Err(NotesError::NotFound {
            notes_ref: notes_ref.to_string(),
            object: object_str.to_string(),
        });
    }
    Ok(existing.blob)
}

/// Add a binary-safe note to an object (`CSN-14` / `TC-2063`).
///
/// Persists the note blob plus Git-compatible notes `Tree` and parent-chained
/// `Commit` objects FIRST (surfacing any object-store failure before mutating
/// any database state), then commits BOTH the `(notes_ref, object, blob)` row
/// and the `refs/notes/*` generic ref + reflog in a single atomic transaction
/// on both SQLite and Redb.
pub async fn add_bytes(
    notes_ref: &str,
    object: &str,
    content: &[u8],
    force: bool,
) -> Result<AddNoteResult, NotesError> {
    validate_notes_ref(notes_ref)?;
    let object_hash = resolve_object(Some(object)).await?;
    let object_str = object_hash.to_string();

    let current_map = load_notes_map(notes_ref).await?;
    if !force && current_map.contains_key(&object_str) {
        return Err(NotesError::AlreadyExists {
            notes_ref: notes_ref.to_string(),
            object: object_str,
        });
    }

    let blob = git_internal::internal::object::blob::Blob::from_content_bytes(content.to_vec());
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    storage
        .put(&blob.id, &blob.data, blob.get_type())
        .map_err(NotesError::StoreBlobFailed)?;
    let note_hash = blob.id.to_string();

    for attempt in 0..3 {
        let mut post_map = if attempt == 0 {
            current_map.clone()
        } else {
            let fresh = load_notes_map(notes_ref).await?;
            if !force && fresh.contains_key(&object_str) {
                return Err(NotesError::AlreadyExists {
                    notes_ref: notes_ref.to_string(),
                    object: object_str,
                });
            }
            fresh
        };
        post_map.insert(object_str.clone(), note_hash.clone());
        let (commit_oid, prev_oid) =
            build_and_persist_notes_commit(notes_ref, &post_map, "add").await?;
        let op = if force {
            crate::storage::UpdateRefNoteOp::Upsert {
                object: object_str.clone(),
                blob: note_hash.clone(),
            }
        } else {
            crate::storage::UpdateRefNoteOp::InsertIfAbsent {
                object: object_str.clone(),
                blob: note_hash.clone(),
            }
        };
        match commit_notes_and_ref_atomic(notes_ref, commit_oid, prev_oid, vec![op], false, "add")
            .await?
        {
            crate::storage::UpdateRefBatchOutcome::Applied(_) => {
                return Ok(AddNoteResult {
                    notes_ref: notes_ref.to_string(),
                    object: object_str,
                    note_hash,
                });
            }
            crate::storage::UpdateRefBatchOutcome::Rejected {
                rejection: crate::storage::UpdateRefBatchRejection::NotesConflict { object, .. },
                ..
            } => {
                return Err(NotesError::AlreadyExists {
                    notes_ref: notes_ref.to_string(),
                    object,
                });
            }
            crate::storage::UpdateRefBatchOutcome::Rejected {
                rejection:
                    crate::storage::UpdateRefBatchRejection::CasMismatch { .. }
                    | crate::storage::UpdateRefBatchRejection::MustNotExist { .. },
                ..
            } if attempt < 2 => continue,
            crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
                return Err(NotesError::from(DbErr::Custom(format!(
                    "failed to commit note add for '{notes_ref}': {rejection:?}"
                ))));
            }
        }
    }

    Err(NotesError::from(DbErr::Custom(format!(
        "concurrent update conflict while adding note in '{notes_ref}'"
    ))))
}

/// Add a note to an object.
///
/// Creates a blob from `message`, stores it in the object database, and
/// inserts a row into the `notes` table. If `force` is true, overwrites an
/// existing note for the same (`notes_ref`, `object`) pair.
pub async fn add(
    notes_ref: &str,
    object: &str,
    message: &str,
    force: bool,
) -> Result<AddNoteResult, NotesError> {
    add_bytes(notes_ref, object, message.as_bytes(), force).await
}

/// List notes in a notes ref.
///
/// When `object` is `Some`, returns only the note (if any) for that object.
/// When `None`, returns all notes in the given notes ref.
pub async fn list(notes_ref: &str, object: Option<&str>) -> Result<Vec<NoteEntry>, NotesError> {
    validate_notes_ref(notes_ref)?;
    let resolved_opt = match object {
        Some(obj) => Some(resolve_object(Some(obj)).await?.to_string()),
        None => None,
    };

    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
            list_with_store(store.as_ref(), notes_ref, resolved_opt.as_deref()).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;

            if let Some(obj_str) = resolved_opt {
                let rows = db
                    .query_all_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "SELECT blob, object FROM notes WHERE notes_ref = ? AND object = ?",
                        [notes_ref.into(), obj_str.clone().into()],
                    ))
                    .await?;
                if rows.is_empty() {
                    return Ok(vec![NoteEntry {
                        note_hash: None,
                        annotated_object: obj_str,
                    }]);
                }
                Ok(rows
                    .iter()
                    .map(|row| NoteEntry {
                        note_hash: Some(row.try_get::<String>("", "blob").unwrap_or_default()),
                        annotated_object: row.try_get::<String>("", "object").unwrap_or_default(),
                    })
                    .collect())
            } else {
                let rows = db
                    .query_all_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Sqlite,
                        "SELECT blob, object FROM notes WHERE notes_ref = ?",
                        [notes_ref.into()],
                    ))
                    .await?;
                Ok(rows
                    .iter()
                    .map(|row| NoteEntry {
                        note_hash: Some(row.try_get::<String>("", "blob").unwrap_or_default()),
                        annotated_object: row.try_get::<String>("", "object").unwrap_or_default(),
                    })
                    .collect())
            }
        }
    }
}

/// Show the raw note bytes for an object (`CSN-14` / `TC-2063`).
pub async fn show_bytes(
    notes_ref: &str,
    object: Option<&str>,
) -> Result<(String, String, Vec<u8>), NotesError> {
    validate_notes_ref(notes_ref)?;
    let obj_hash = resolve_object(object).await?;
    let obj_str = obj_hash.to_string();

    let blob_hash_opt = match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?;
            store
                .get_note(notes_ref, &obj_str)
                .await
                .map_err(|err| NotesError::from(DbErr::Custom(err.to_string())))?
                .map(|r| r.blob)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            find_note_blob(&db, notes_ref, &obj_str).await?
        }
    };

    let blob_hash = match blob_hash_opt {
        Some(b) => b,
        None => {
            return Err(NotesError::NotFound {
                notes_ref: notes_ref.to_string(),
                object: obj_str,
            });
        }
    };

    let blob_hash_parsed = crate::internal::object_format::parse_repo_oid(&blob_hash)
        .map_err(|e| NotesError::InvalidObject(blob_hash.clone(), e.to_string()))?;
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    let data = storage.get(&blob_hash_parsed).map_err(|e| {
        NotesError::InvalidObject(blob_hash.clone(), format!("failed to read blob: {e}"))
    })?;

    Ok((obj_str, blob_hash, data))
}

/// Show the note text for an object.
pub async fn show(
    notes_ref: &str,
    object: Option<&str>,
) -> Result<(String, String, String), NotesError> {
    let (obj_str, blob_hash, data) = show_bytes(notes_ref, object).await?;
    let text = String::from_utf8_lossy(&data).to_string();
    Ok((obj_str, blob_hash, text))
}

/// Remove notes for one or more objects.
///
/// Resolves and verifies every object first, persists the post-removal Git
/// notes `Tree` + `Commit` objects BEFORE mutating any database state, and
/// deletes all verified rows plus updates `refs/notes/*` inside a single
/// atomic transaction on both SQLite and Redb.
///
/// Returns the list of (object, note_hash) that were removed.
pub async fn remove(
    notes_ref: &str,
    objects: &[String],
) -> Result<Vec<(String, String)>, NotesError> {
    validate_notes_ref(notes_ref)?;

    let current_map = load_notes_map(notes_ref).await?;

    // Phase 1: resolve and verify every target before writing anything.
    let mut to_delete: Vec<(String, String)> = Vec::new();
    for obj in objects {
        let resolved = resolve_object(Some(obj)).await?;
        let obj_str = resolved.to_string();
        let blob_hash = current_map
            .get(&obj_str)
            .cloned()
            .ok_or_else(|| NotesError::NotFound {
                notes_ref: notes_ref.to_string(),
                object: obj_str.clone(),
            })?;
        to_delete.push((obj_str, blob_hash));
    }

    if to_delete.is_empty() {
        return Ok(to_delete);
    }

    let mut post_map = current_map;
    for (obj_str, _) in &to_delete {
        post_map.remove(obj_str);
    }

    // Phase 2: persist the post-removal Git notes Tree + Commit FIRST
    // (propagating any object-store error before mutating the database).
    let (commit_oid, prev_oid) =
        build_and_persist_notes_commit(notes_ref, &post_map, "remove").await?;

    // Phase 3: atomically delete all verified rows (CAS on blob) AND update
    // `refs/notes/*` in one transaction.
    let ops: Vec<crate::storage::UpdateRefNoteOp> = to_delete
        .iter()
        .map(
            |(obj_str, blob_hash)| crate::storage::UpdateRefNoteOp::DeleteIfMatches {
                object: obj_str.clone(),
                expected_blob: blob_hash.clone(),
            },
        )
        .collect();
    match commit_notes_and_ref_atomic(notes_ref, commit_oid, prev_oid, ops, false, "remove").await?
    {
        crate::storage::UpdateRefBatchOutcome::Applied(_) => Ok(to_delete),
        crate::storage::UpdateRefBatchOutcome::Rejected {
            rejection: crate::storage::UpdateRefBatchRejection::NotesConflict { object, .. },
            ..
        } => Err(NotesError::NotFound {
            notes_ref: notes_ref.to_string(),
            object,
        }),
        crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
            Err(NotesError::from(DbErr::Custom(format!(
                "failed to commit note removal for '{notes_ref}': {rejection:?}"
            ))))
        }
    }
}

/// Remove notes whose annotated object no longer exists in the object store
/// (`notes prune`). Returns the object ids actually pruned (sorted). With
/// `dry_run`, the stale notes are reported but not deleted.
///
/// A note is stale only when its annotated object is genuinely absent
/// (`GitError::ObjectNotFound`) or its id is malformed; any other object-store
/// read error aborts the whole prune (so a transient/corrupt read never deletes
/// a still-valid note). Post-prune Git notes `Tree` + `Commit` objects are
/// persisted BEFORE mutating any DB rows, and the CAS row deletes plus
/// `refs/notes/*` ref update commit in one atomic transaction.
pub async fn prune(notes_ref: &str, dry_run: bool) -> Result<Vec<String>, NotesError> {
    validate_notes_ref(notes_ref)?;

    let storage = util::objects_storage()?;
    for attempt in 0..3 {
        let all_entries = list(notes_ref, None).await?;
        let mut current_map = BTreeMap::new();
        let mut stale: Vec<(String, Option<String>)> = Vec::new();
        for entry in all_entries {
            if let Some(blob) = &entry.note_hash {
                current_map.insert(entry.annotated_object.clone(), blob.clone());
            }
            let missing = match crate::internal::object_format::parse_repo_oid(
                &entry.annotated_object,
            ) {
                Err(_) => true,
                Ok(hash) => match storage.get(&hash) {
                    Ok(_) => false,
                    Err(GitError::ObjectNotFound(_)) => true,
                    Err(other) => {
                        return Err(NotesError::ResolveFailed(format!(
                            "failed to check object {} while pruning notes in {notes_ref}: {other}",
                            entry.annotated_object
                        )));
                    }
                },
            };
            if missing {
                stale.push((entry.annotated_object, entry.note_hash));
            }
        }
        stale.sort();
        stale.dedup();

        if dry_run || stale.is_empty() {
            return Ok(stale.into_iter().map(|(object, _)| object).collect());
        }

        let mut post_map = current_map;
        for (object, _) in &stale {
            post_map.remove(object);
        }

        // Persist post-prune Git notes Tree + Commit FIRST (propagating errors
        // before mutating any DB rows).
        let (commit_oid, prev_oid) =
            build_and_persist_notes_commit(notes_ref, &post_map, "prune").await?;

        let ops: Vec<crate::storage::UpdateRefNoteOp> = stale
            .iter()
            .map(|(object, blob)| match blob {
                Some(expected_blob) => crate::storage::UpdateRefNoteOp::DeleteIfMatches {
                    object: object.clone(),
                    expected_blob: expected_blob.clone(),
                },
                None => crate::storage::UpdateRefNoteOp::Delete {
                    object: object.clone(),
                },
            })
            .collect();

        match commit_notes_and_ref_atomic(notes_ref, commit_oid, prev_oid, ops, false, "prune")
            .await?
        {
            crate::storage::UpdateRefBatchOutcome::Applied(_) => {
                return Ok(stale.into_iter().map(|(object, _)| object).collect());
            }
            crate::storage::UpdateRefBatchOutcome::Rejected {
                rejection:
                    crate::storage::UpdateRefBatchRejection::NotesConflict { .. }
                    | crate::storage::UpdateRefBatchRejection::CasMismatch { .. }
                    | crate::storage::UpdateRefBatchRejection::MustNotExist { .. },
                ..
            } if attempt < 2 => continue,
            crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
                return Err(NotesError::from(DbErr::Custom(format!(
                    "failed to commit notes prune for '{notes_ref}': {rejection:?}"
                ))));
            }
        }
    }

    Err(NotesError::from(DbErr::Custom(format!(
        "concurrent update conflict while pruning notes in '{notes_ref}'"
    ))))
}

/// Merge the notes of `other_ref` into `notes_ref` (`notes merge <other-ref>`).
///
/// Persists any resolved note blobs plus the post-merge Git notes `Tree` and
/// `Commit` objects FIRST (surfacing any object-store error before mutating the
/// database), then commits both the CAS `notes` rows and `refs/notes/*` in a
/// single atomic transaction on both SQLite and Redb.
pub async fn merge(
    notes_ref: &str,
    other_ref: &str,
    strategy: NoteMergeStrategy,
) -> Result<MergeNotesResult, NotesError> {
    validate_notes_ref(notes_ref)?;
    validate_notes_ref(other_ref)?;
    // All merge forms take the same worktree-scoped lock before touching state.
    let _lock = NotesMergeLock::acquire()?;
    ensure_no_merge_in_progress()?;

    let current_map = load_notes_map(notes_ref).await?;
    let other_map = load_notes_map(other_ref).await?;

    // Classify every object annotated in `other_ref` against the current ref.
    let mut to_copy: Vec<(String, String)> = Vec::new(); // (object, other_blob)
    let mut conflicts: Vec<(String, String, String)> = Vec::new(); // (object, current_blob, other_blob)
    let mut skipped = 0usize;
    for (object, other_blob) in other_map {
        match current_map.get(&object) {
            None => to_copy.push((object, other_blob)),
            Some(current) if *current == other_blob => skipped += 1,
            Some(current) => conflicts.push((object, current.clone(), other_blob)),
        }
    }

    // `Manual` leaves the `notes` table untouched and materializes the conflict
    // worktree plus the versioned state file for hand resolution.
    if strategy == NoteMergeStrategy::Manual && !conflicts.is_empty() {
        write_manual_conflict_state(notes_ref, other_ref, &to_copy, &conflicts)?;
        let objects = conflicts.into_iter().map(|(object, ..)| object).collect();
        return Err(NotesError::MergeConflict {
            notes_ref: notes_ref.to_string(),
            objects,
        });
    }

    // Precompute the resolved blob for each conflict BEFORE persisting the tree
    // or opening the DB transaction. `None` means "keep current" (`ours`).
    let mut conflict_updates: Vec<(&str, Option<String>, &str)> = Vec::new();
    for (object, current_blob, other_blob) in &conflicts {
        let new_blob = match strategy {
            NoteMergeStrategy::Ours => None,
            NoteMergeStrategy::Theirs => Some(other_blob.clone()),
            NoteMergeStrategy::Union => {
                let combined = format!(
                    "{}\n{}",
                    load_blob_text(current_blob)?.trim_end_matches('\n'),
                    load_blob_text(other_blob)?
                );
                Some(store_blob_text(&combined)?)
            }
            NoteMergeStrategy::CatSortUniq => {
                let mut lines: Vec<String> = load_blob_text(current_blob)?
                    .lines()
                    .chain(load_blob_text(other_blob)?.lines())
                    .map(str::to_string)
                    .collect();
                lines.sort();
                lines.dedup();
                Some(store_blob_text(&format!("{}\n", lines.join("\n")))?)
            }
            NoteMergeStrategy::Manual => unreachable!("manual conflicts aborted above"),
        };
        conflict_updates.push((object.as_str(), new_blob, current_blob.as_str()));
    }

    let merged = to_copy.len() + conflicts.len();
    let mut ops: Vec<crate::storage::UpdateRefNoteOp> = Vec::new();
    let mut post_map = current_map;
    for (object, blob) in &to_copy {
        ops.push(crate::storage::UpdateRefNoteOp::InsertIfAbsent {
            object: object.clone(),
            blob: blob.clone(),
        });
        post_map.insert(object.clone(), blob.clone());
    }
    for (object, new_blob, expected_current) in &conflict_updates {
        if let Some(blob) = new_blob {
            ops.push(crate::storage::UpdateRefNoteOp::UpdateIfMatches {
                object: (*object).to_string(),
                expected_blob: (*expected_current).to_string(),
                new_blob: blob.clone(),
            });
            post_map.insert((*object).to_string(), blob.clone());
        }
    }

    if merged > 0 {
        let (commit_oid, prev_oid) =
            build_and_persist_notes_commit(notes_ref, &post_map, "merge").await?;
        match commit_notes_and_ref_atomic(notes_ref, commit_oid, prev_oid, ops, false, "merge")
            .await?
        {
            crate::storage::UpdateRefBatchOutcome::Applied(_) => {}
            crate::storage::UpdateRefBatchOutcome::Rejected {
                rejection: crate::storage::UpdateRefBatchRejection::NotesConflict { object, .. },
                ..
            } => {
                return Err(NotesError::MergeRaced { object });
            }
            crate::storage::UpdateRefBatchOutcome::Rejected { rejection, .. } => {
                return Err(NotesError::MergeRaced {
                    object: format!("{notes_ref}: {rejection:?}"),
                });
            }
        }
    }

    let resolved_conflicts: Vec<String> =
        conflicts.into_iter().map(|(object, ..)| object).collect();

    Ok(MergeNotesResult {
        notes_ref: notes_ref.to_string(),
        other_ref: other_ref.to_string(),
        merged,
        skipped,
        resolved_conflicts,
    })
}

/// Load a note blob's content as text (for the `union`/`cat_sort_uniq` strategies).
fn load_blob_text(blob_hash: &str) -> Result<String, NotesError> {
    let parsed = crate::internal::object_format::parse_repo_oid(blob_hash)
        .map_err(|e| NotesError::InvalidObject(blob_hash.to_string(), e.to_string()))?;
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    let data = storage.get(&parsed).map_err(|e| {
        NotesError::InvalidObject(blob_hash.to_string(), format!("failed to read blob: {e}"))
    })?;
    Ok(String::from_utf8_lossy(&data).to_string())
}

/// Store `text` as a note blob and return its hash (for strategies that build a
/// new merged note).
fn store_blob_text(text: &str) -> Result<String, NotesError> {
    let blob = git_internal::internal::object::blob::Blob::from_content(text);
    let storage =
        crate::utils::client_storage::ClientStorage::try_init(crate::utils::path::objects())?;
    storage
        .put(&blob.id, &blob.data, blob.get_type())
        .map_err(NotesError::StoreBlobFailed)?;
    Ok(blob.id.to_string())
}

/// Find the blob hash for a note, if it exists.
async fn find_note_blob(
    db: &sea_orm::DatabaseConnection,
    notes_ref: &str,
    object: &str,
) -> Result<Option<String>, DbErr> {
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT blob FROM notes WHERE notes_ref = ? AND object = ?",
            [notes_ref.into(), object.into()],
        ))
        .await?;
    Ok(rows
        .first()
        .map(|row| row.try_get::<String>("", "blob").unwrap_or_default()))
}
