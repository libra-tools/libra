//! Bounded working-copy snapshots for operation-log v2.
//!
//! A workspace snapshot is a content-addressed manifest, not a Git commit.
//! The scanner records the index view and the visible working-copy files while
//! keeping the raw index bytes as a separate blob.  This deliberately leaves
//! publication and pointer advancement to the operation middleware.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use git_internal::{
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{
            tree::{TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use super::{
    PinnedRequestScope,
    facet::{FacetCaptureCtx, FacetError},
    facets::registry_for_scope_with_max_index_bytes,
    view::{
        CapturePolicy, Completeness, HeadState, WORKSPACE_SNAPSHOT_SCHEMA_VERSION,
        WorkspaceSnapshotV2,
    },
};
use crate::{
    internal::{
        config::{ConfigKv, parse_git_bool},
        worktree_io::{
            default_worktree_io,
            executor::{ExecutorError, WorktreeIo},
            protocol::{
                IoEvent, IoRequest, bytes_to_path, path_to_bytes, relative_worktree_path,
                unwrap_wire,
            },
        },
    },
    utils::{
        attributes::{self, AttributeState},
        client_storage::ClientStorage,
        ignore::{self, IgnorePolicy},
        stat_diff, util,
    },
};

mod gitlinks;
use gitlinks::BoundaryMatch;

// A repository with a large working tree must still get a bounded capture,
// but five seconds is too small for the 2k-file rename and compatibility
// fixtures on a busy CI worker.  The deadline remains shared by enumeration,
// hashing, and persistence.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_FILES: usize = 100_000;
const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

fn in_process_test_host() -> bool {
    // Unit-test executables can be emitted under `target/.../build/.../out`
    // by the generated test harness, not only `target/.../deps`. They cannot
    // re-enter the production CLI worker, so compile-time test builds must
    // always use the bounded in-process capability seam. Non-test callers
    // retain the existing path-based behavior below.
    if cfg!(test) {
        return true;
    }
    std::env::current_exe()
        .ok()
        .is_some_and(|path| is_cargo_test_harness_executable(&path))
}

fn is_cargo_test_harness_executable(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.file_name().is_some_and(|name| name == "deps") {
        return true;
    }

    // Cargo's generated integration-test harnesses run from
    // `target/.../build/<package>/<package-hash>/out/<test-name>`.
    parent.file_name().is_some_and(|name| name == "out")
        && parent
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|name| name == "build")
}

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("working-copy scan failed: {0}")]
    Io(#[from] io::Error),
    #[error("working-copy scan exceeded its budget: {0}")]
    Budget(String),
    #[error("working-copy entry is unstable while being read: {0}")]
    Unstable(PathBuf),
    #[error("working-copy I/O worker failed: {0}")]
    Worker(String),
    #[error("index could not be read: {0}")]
    Index(String),
}

#[derive(Debug, Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error("snapshot object write failed: {0}")]
    Object(String),
    #[error("{message}")]
    MarkerBatchFlush {
        stored_objects: usize,
        message: String,
    },
    #[error("snapshot manifest is invalid: {0}")]
    View(#[from] super::view::ViewError),
    #[error("state facet error: {0}")]
    Facet(#[from] FacetError),
    #[error("index metadata could not be read: {0}")]
    Index(String),
    #[error("HEAD could not be read: {0}")]
    Head(#[from] io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanResult {
    pub tracked: BTreeMap<String, ObjectHash>,
    pub untracked: BTreeMap<String, ObjectHash>,
    pub completeness: Completeness,
    pub bytes: u64,
    /// Tracked paths whose scan reused the index oid (blob verified present).
    /// `persist_files` skips read/`put_blob` for these keys.
    pub(crate) reused_index_oid: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOutcome {
    pub snapshot_oid: ObjectHash,
    pub content_oid: ObjectHash,
    pub snapshot: WorkspaceSnapshotV2,
    pub changed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UntrackedManifest {
    schema_version: u32,
    files: BTreeMap<String, ObjectHash>,
}

/// Captures one pinned worktree.  `capture` never creates an Operation or a
/// commit OID; the caller that owns the operation transaction publishes the
/// manifest and advances the sidecar pointer after its CAS succeeds.
pub struct WorkspaceSnapshotter {
    pub scope: PinnedRequestScope,
    pub(crate) io: Arc<WorktreeIo>,
    pub pointer: super::WorkspaceStatePointer,
    pub capture_policy: CapturePolicy,
    storage: Option<ClientStorage>,
    timeout: Duration,
    max_files: usize,
    max_bytes: u64,
    /// ADR-BRL-04: reuse index oid for tracked files that pass every
    /// equivalence check. Tests force-disable via [`Self::with_stat_short_circuit`].
    stat_short_circuit: bool,
    /// Debug counters for G7/G8: worker hash submissions during scan.
    scan_hash_submissions: AtomicUsize,
    /// Debug counters for G7/G8: `read_stable_file` calls during persist.
    persist_reads: AtomicUsize,
    /// Debug counters for G7/G8: content `put_blob` calls during persist.
    persist_put_blobs: AtomicUsize,
    #[cfg(test)]
    after_index_preload_hook: Option<Box<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_facet_capture_hook: Option<Box<dyn Fn() + Send + Sync>>,
}

type PersistedSnapshotFiles = (
    BTreeMap<String, ObjectHash>,
    BTreeMap<String, TreeItemMode>,
    bool,
);

impl WorkspaceSnapshotter {
    pub fn new(scope: PinnedRequestScope, pointer: super::WorkspaceStatePointer) -> Self {
        Self {
            scope,
            io: Arc::new(default_worktree_io()),
            pointer,
            capture_policy: CapturePolicy::TrackedAndUntracked,
            storage: None,
            timeout: DEFAULT_TIMEOUT,
            max_files: DEFAULT_MAX_FILES,
            max_bytes: DEFAULT_MAX_BYTES,
            stat_short_circuit: true,
            scan_hash_submissions: AtomicUsize::new(0),
            persist_reads: AtomicUsize::new(0),
            persist_put_blobs: AtomicUsize::new(0),
            #[cfg(test)]
            after_index_preload_hook: None,
            #[cfg(test)]
            before_facet_capture_hook: None,
        }
    }

    #[cfg(test)]
    fn with_after_index_preload_hook(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.after_index_preload_hook = Some(Box::new(hook));
        self
    }

    #[cfg(test)]
    fn with_before_facet_capture_hook(mut self, hook: impl Fn() + Send + Sync + 'static) -> Self {
        self.before_facet_capture_hook = Some(Box::new(hook));
        self
    }

    #[allow(dead_code)] // constructed by tests to pin WorktreeIo-backed snapshot writes
    pub(crate) fn with_io(mut self, io: Arc<WorktreeIo>) -> Self {
        self.io = io;
        self
    }

    pub(crate) fn with_storage(mut self, storage: ClientStorage) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Test seam: force-disable ADR-BRL-04 short-circuit for A/B equivalence.
    #[allow(dead_code)]
    pub(crate) fn with_stat_short_circuit(mut self, enabled: bool) -> Self {
        self.stat_short_circuit = enabled;
        self
    }

    pub fn with_limits(mut self, timeout: Duration, max_files: usize, max_bytes: u64) -> Self {
        self.timeout = timeout;
        self.max_files = max_files;
        self.max_bytes = max_bytes;
        self
    }

    #[allow(dead_code)] // G7/G8 test counters
    pub(crate) fn scan_hash_submission_count(&self) -> usize {
        self.scan_hash_submissions.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // G7/G8 test counters
    pub(crate) fn persist_read_count(&self) -> usize {
        self.persist_reads.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // G7/G8 test counters
    pub(crate) fn persist_put_blob_count(&self) -> usize {
        self.persist_put_blobs.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // G7/G8 test counters
    pub(crate) fn reset_stat_short_circuit_counters(&self) {
        self.scan_hash_submissions.store(0, Ordering::Relaxed);
        self.persist_reads.store(0, Ordering::Relaxed);
        self.persist_put_blobs.store(0, Ordering::Relaxed);
    }

    /// Scan tracked and visible untracked files through the bounded worker.
    pub async fn scan_working_copy(&self) -> Result<ScanResult, ScanError> {
        self.scan_working_copy_until(Instant::now() + self.timeout)
            .await
    }

    async fn scan_working_copy_until(&self, deadline: Instant) -> Result<ScanResult, ScanError> {
        self.scan_working_copy_until_with_index(deadline, None)
            .await
    }

    async fn scan_working_copy_until_with_index(
        &self,
        deadline: Instant,
        preloaded_index: Option<Option<&OpenedIndex>>,
    ) -> Result<ScanResult, ScanError> {
        if self.is_bare().await? {
            // Bare storage is not a working tree. In particular, its database,
            // object store and locks must never become untracked file blobs.
            // capture_inner still validates HEAD and captures the raw index
            // and state facets independently of this empty file scan.
            return Ok(ScanResult {
                tracked: BTreeMap::new(),
                untracked: BTreeMap::new(),
                completeness: Completeness::Full,
                bytes: 0,
                reused_index_oid: BTreeSet::new(),
            });
        }
        let loaded_index;
        let opened_index = if let Some(opened) = preloaded_index {
            opened
        } else {
            let index_path = self.scope.gitdir.join("index");
            loaded_index =
                read_index_nofollow_bounded(&index_path, self.max_bytes).map_err(|error| {
                    match error {
                        IndexReadError::TooLarge { .. } => {
                            ScanError::Budget("raw index byte limit".to_string())
                        }
                        other => ScanError::Index(other.to_string()),
                    }
                })?;
            loaded_index.as_ref()
        };
        let index_file_mtime = opened_index.and_then(|opened| opened.modified);
        let index_len_mismatch = opened_index.is_some_and(OpenedIndex::has_length_mismatch);
        let (index, index_valid) = match opened_index {
            // Only an actually absent entry is a valid unborn index.
            None => (Index::new(), true),
            Some(opened) => match parse_index_from_bytes(&opened.bytes)
                .map_err(|error| ScanError::Index(error.to_string()))?
            {
                Some(index) => (index, true),
                // Raw bytes are captured separately; the wrapped
                // command remains responsible for its typed error.
                None => (Index::new(), false),
            },
        };
        let mut tracked_names = BTreeSet::new();
        let (all_files, listing_complete) = if index_valid {
            self.list_visible_files(&index, deadline)?
        } else {
            // A corrupt index cannot identify opaque gitlink boundaries. Keep
            // its raw bytes in the partial snapshot without reading user files.
            (Vec::new(), false)
        };
        let mut tracked = BTreeMap::new();
        let mut untracked = BTreeMap::new();
        let mut reused_index_oid = BTreeSet::new();
        let mut bytes = 0u64;
        let storage = match self.storage.clone() {
            Some(storage) => storage,
            None => ClientStorage::try_init_local(self.scope.storage.join("objects"))?,
        };
        let autocrlf = self.autocrlf_enabled().await;
        let root_dir = if all_files.is_empty() {
            None
        } else {
            Some(crate::utils::beneath::open_root(&self.scope.worktree_root)?)
        };

        for entry in index.tracked_entries(0) {
            tracked_names.insert(entry.name.clone());
        }
        let mut complete =
            index_valid && !index_len_mismatch && listing_complete && Instant::now() <= deadline;
        {
            let mut lstat_cache = root_dir.as_ref().map(LstatDirCache::new);
            for relative in all_files {
                if Instant::now() > deadline {
                    complete = false;
                    break;
                }
                if tracked.len() + untracked.len() >= self.max_files {
                    complete = false;
                    break;
                }
                let relative = relative_worktree_path(
                    &path_to_bytes(&self.scope.worktree_root),
                    &relative,
                    false,
                )?;
                let key = relative.to_string_lossy().replace('\\', "/");
                if path_has_symlink_leading_component(&self.scope.worktree_root, &relative) {
                    // Git's `has_symlink_leading_path`: the path is absent from the
                    // logical worktree; never follow the link or reparse point.
                    complete = false;
                    continue;
                }
                let Some(cache) = lstat_cache.as_mut() else {
                    complete = false;
                    continue;
                };
                let stat = match cache.lstat(&relative) {
                    Ok(stat) => stat,
                    Err(error) if is_raced_or_symlink_rejection(&error) => {
                        complete = false;
                        continue;
                    }
                    Err(error) => return Err(ScanError::Io(error)),
                };
                let content_len = stat.raw.len;
                let short_circuit_oid = if self.stat_short_circuit && tracked_names.contains(&key) {
                    try_reuse_index_oid_with_stat(
                        &ShortCircuitCtx {
                            index: &index,
                            index_file_mtime,
                            autocrlf,
                            worktree_root: &self.scope.worktree_root,
                            storage: &storage,
                        },
                        &key,
                        &relative,
                        &stat,
                    )?
                } else {
                    None
                };
                let (oid, reused) = if let Some(oid) = short_circuit_oid {
                    (oid, true)
                } else {
                    self.scan_hash_submissions.fetch_add(1, Ordering::Relaxed);
                    let oid = match self.hash_file(&relative, deadline) {
                        Ok(oid) => oid,
                        Err(ScanError::Budget(_)) => {
                            complete = false;
                            break;
                        }
                        Err(ScanError::Unstable(_)) => {
                            complete = false;
                            continue;
                        }
                        Err(ScanError::Io(error)) if is_raced_or_symlink_rejection(&error) => {
                            // The directory listing and the hash are a bounded
                            // snapshot attempt, not a filesystem freeze.  A path
                            // disappearing or turning into a symlink/reparse point
                            // between them makes the capture partial rather than a
                            // fatal I/O error.
                            complete = false;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    (oid, false)
                };
                bytes = bytes.saturating_add(content_len);
                if bytes > self.max_bytes {
                    complete = false;
                    break;
                }
                if tracked_names.contains(&key) {
                    if reused {
                        reused_index_oid.insert(key.clone());
                    }
                    tracked.insert(key, oid);
                } else if matches!(self.capture_policy, CapturePolicy::TrackedAndUntracked) {
                    untracked.insert(key, oid);
                }
            }
        }

        let completeness = if complete {
            // A missing tracked path is a coherent deletion in the working
            // copy, not an incomplete scan.  Listing errors and budget/time
            // exhaustion still set `complete = false` above.
            Completeness::Full
        } else {
            Completeness::Partial
        };
        Ok(ScanResult {
            tracked,
            untracked,
            completeness,
            bytes,
            reused_index_oid,
        })
    }

    async fn is_bare(&self) -> Result<bool, ScanError> {
        if crate::utils::util::global_bare_context_active() {
            return Ok(true);
        }
        if self.scope.scope.worktree_id().is_some() {
            return Ok(false);
        }
        // Read only this request's repository. The directory name cannot
        // classify `init --bare .libra`, and global config is not authoritative.
        let backend =
            crate::storage::runtime::detect_repo_backend(&self.scope.storage).map_err(|error| {
                io::Error::other(format!("cannot detect repository backend: {error}"))
            })?;
        let entry = match backend {
            crate::storage::StorageBackendKind::Redb => {
                let store =
                    crate::storage::runtime::open_repo_config_store_read_only(&self.scope.storage)
                        .await
                        .map_err(|error| {
                            io::Error::other(format!(
                                "cannot open repository config store: {error}"
                            ))
                        })?;
                ConfigKv::get_with_store(&*store, "core.bare")
                    .await
                    .map_err(|error| {
                        io::Error::other(format!("cannot read repository core.bare: {error}"))
                    })?
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_path = self.scope.storage.join(util::DATABASE);
                let db = crate::internal::db::get_db_conn_instance_for_path(&db_path).await?;
                ConfigKv::get_with_conn(&db, "core.bare")
                    .await
                    .map_err(|error| {
                        io::Error::other(format!("cannot read repository core.bare: {error}"))
                    })?
            }
        };
        match entry {
            Some(entry) => parse_git_bool(&entry.value).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid repository core.bare value",
                )
                .into()
            }),
            // Older repositories may predate the flag; use the pinned layout.
            None => Ok(self.scope.worktree_root == self.scope.storage),
        }
    }

    async fn autocrlf_enabled(&self) -> bool {
        let Ok(backend) = crate::storage::runtime::detect_repo_backend(&self.scope.storage) else {
            return true;
        };
        match backend {
            crate::storage::StorageBackendKind::Redb => {
                let Ok(store) =
                    crate::storage::runtime::open_repo_config_store_read_only(&self.scope.storage)
                        .await
                else {
                    return true;
                };
                match ConfigKv::get_bool_with_store(&*store, "core.autocrlf").await {
                    Ok(Some(true)) => true,
                    Ok(Some(false)) | Ok(None) => false,
                    Err(_) => true,
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_path = self.scope.storage.join(util::DATABASE);
                let Ok(db) = crate::internal::db::get_db_conn_instance_for_path(&db_path).await
                else {
                    // Fail closed: without a readable config we cannot prove conversion is off.
                    return true;
                };
                match ConfigKv::get_bool_with_conn(&db, "core.autocrlf").await {
                    Ok(Some(true)) => true,
                    Ok(Some(false)) | Ok(None) => false,
                    Err(_) => true,
                }
            }
        }
    }

    /// Capture immutable blobs and a canonical `WorkspaceSnapshotV2` manifest.
    pub async fn capture(&mut self) -> Result<SnapshotOutcome, SnapshotError> {
        // ADR-OI-04: batch the marker publication for all snapshot objects;
        // on error nothing is enqueued (payloads stay stored and a retry
        // re-registers them).
        let storage = match self.storage.clone() {
            Some(storage) => storage,
            None => ClientStorage::try_init_local(self.scope.storage.join("objects"))?,
        };
        storage.begin_object_index_batch();
        let result = self.capture_inner().await;
        match result {
            Ok(outcome) => {
                let stored_objects = storage.pending_object_index_batch_count();
                storage
                    .end_object_index_batch_replayed()
                    .await
                    .map_err(|error| SnapshotError::MarkerBatchFlush {
                        stored_objects,
                        message: error.to_string(),
                    })?;
                Ok(outcome)
            }
            Err(error) => {
                storage.abort_object_index_batch();
                Err(error)
            }
        }
    }

    async fn capture_inner(&mut self) -> Result<SnapshotOutcome, SnapshotError> {
        let deadline = Instant::now() + self.timeout;
        // Validate authoritative repository state before scanning or writing snapshot objects.
        let head = read_head(&self.scope).await?;
        let index_path = self.scope.gitdir.join("index");
        let opened_before = read_index_nofollow_bounded(&index_path, self.max_bytes)
            .map_err(|error| SnapshotError::Index(error.to_string()))?;
        let before_fingerprint = index_fingerprint(opened_before.as_ref());
        let before_len_mismatch = opened_before
            .as_ref()
            .is_some_and(OpenedIndex::has_length_mismatch);
        #[cfg(test)]
        if let Some(hook) = &self.after_index_preload_hook {
            hook();
        }
        let scan = self
            .scan_working_copy_until_with_index(deadline, Some(opened_before.as_ref()))
            .await
            .map_err(|error| match error {
                ScanError::Index(message) => SnapshotError::Index(message),
                ScanError::Budget(message) if message.contains("raw index") => {
                    SnapshotError::Index(message)
                }
                other => SnapshotError::Scan(other),
            })?;
        let storage = match self.storage.clone() {
            Some(storage) => storage,
            None => ClientStorage::try_init_local(self.scope.storage.join("objects"))?,
        };
        let opened_after = read_index_nofollow_bounded(&index_path, self.max_bytes)
            .map_err(|error| SnapshotError::Index(error.to_string()))?;
        let after_fingerprint = index_fingerprint(opened_after.as_ref());
        let after_len_mismatch = opened_after
            .as_ref()
            .is_some_and(OpenedIndex::has_length_mismatch);
        let mut completeness = scan.completeness;
        if !index_snapshots_consistent(
            &before_fingerprint,
            before_len_mismatch,
            &after_fingerprint,
            after_len_mismatch,
        ) {
            completeness = Completeness::Partial;
        }
        let (index_bytes, index) = match opened_before {
            Some(opened) => {
                let index = match parse_index_from_bytes(&opened.bytes)
                    .map_err(|error| SnapshotError::Index(error.to_string()))?
                {
                    Some(index) => index,
                    None => {
                        // Preserve the raw bytes and publish a partial snapshot;
                        // the wrapped command remains responsible for its typed
                        // index-corruption error.
                        completeness = Completeness::Partial;
                        Index::new()
                    }
                };
                (opened.bytes, index)
            }
            None => (Vec::new(), Index::new()),
        };
        let raw_index_oid = put_blob(&storage, &index_bytes)?;
        #[cfg(test)]
        if let Some(hook) = &self.before_facet_capture_hook {
            hook();
        }
        let registry = registry_for_scope_with_max_index_bytes(
            self.scope.clone(),
            storage.clone(),
            self.max_bytes,
        )?;
        let facet_ctx = FacetCaptureCtx {
            repo_id: None,
            workspace_id: Some(workspace_id(&self.scope)),
        };
        let facet_names = [
            super::FacetName::from("index"),
            super::FacetName::from("sequencer"),
            super::FacetName::from("sparse"),
        ];
        let captures = facet_names
            .iter()
            .map(|name| registry.capture(name, &facet_ctx))
            .collect::<Result<Vec<_>, _>>()?;
        registry.validate_captures(&captures)?;
        let index_facet_capture = captures
            .iter()
            .find(|capture| capture.facet.as_str() == "index");
        if !index_facet_matches_captured_index(
            index_facet_capture,
            before_fingerprint.present,
            raw_index_oid,
        ) {
            completeness = Completeness::Partial;
        }
        let sparse_facet_oid = captures
            .iter()
            .find(|capture| capture.facet.as_str() == "sparse")
            .and_then(|capture| capture.payload_oid);
        let sequencer_facet_oid = captures
            .iter()
            .find(|capture| capture.facet.as_str() == "sequencer")
            .and_then(|capture| capture.payload_oid);
        if !registry.is_fully_restorable(&captures) {
            completeness = Completeness::Partial;
        }
        let (tracked, tracked_modes, tracked_complete) = self.persist_files_with_modes(
            &storage,
            &scan.tracked,
            &scan.reused_index_oid,
            deadline,
        )?;
        let (untracked, untracked_modes, untracked_complete) =
            self.persist_files_with_modes(&storage, &scan.untracked, &BTreeSet::new(), deadline)?;
        if !tracked_complete || !untracked_complete {
            completeness = Completeness::Partial;
        }
        let index_tree_oid = tree_from_index(&storage, &index)?;
        let working_copy_tree_oid = tree_from_working_copy(
            &storage,
            &index,
            &tracked,
            &tracked_modes,
            &untracked,
            &untracked_modes,
            &self.scope.worktree_root,
        )?;
        let untracked_manifest = UntrackedManifest {
            schema_version: 1,
            files: untracked,
        };
        let untracked_bytes = serde_json::to_vec(&untracked_manifest)
            .map_err(|error| SnapshotError::Object(error.to_string()))?;
        let untracked_oid = put_blob(&storage, &untracked_bytes)?;
        let snapshot = WorkspaceSnapshotV2 {
            schema_version: WORKSPACE_SNAPSHOT_SCHEMA_VERSION,
            workspace_id: workspace_id(&self.scope),
            head,
            index_tree_oid,
            raw_index_blob_oid: raw_index_oid,
            working_copy_tree_oid,
            untracked_manifest_oid: untracked_oid,
            sparse_facet_oid,
            sequencer_facet_oid,
            worktree_generation: self.pointer.generation,
            capture_policy: self.capture_policy,
            completeness,
            facet_restore_policies: registry.policies(&captures),
        };
        let manifest = snapshot.to_canonical_bytes()?;
        let snapshot_oid = put_blob(&storage, &manifest)?;
        let mut content_snapshot = snapshot.clone();
        content_snapshot.worktree_generation = 0;
        let content_manifest = content_snapshot.to_canonical_bytes()?;
        let content_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &content_manifest);
        let previous_content_oid = self
            .pointer
            .last_content_oid
            .unwrap_or(self.pointer.last_snapshot_oid);
        Ok(SnapshotOutcome {
            changed: previous_content_oid != content_oid,
            content_oid,
            snapshot_oid,
            snapshot,
        })
    }

    #[cfg(all(test, unix))]
    fn persist_files(
        &self,
        storage: &ClientStorage,
        files: &BTreeMap<String, ObjectHash>,
        reused_index_oid: &BTreeSet<String>,
        deadline: Instant,
    ) -> Result<(BTreeMap<String, ObjectHash>, bool), SnapshotError> {
        let (persisted, _modes, complete) =
            self.persist_files_with_modes(storage, files, reused_index_oid, deadline)?;
        Ok((persisted, complete))
    }

    fn persist_files_with_modes(
        &self,
        storage: &ClientStorage,
        files: &BTreeMap<String, ObjectHash>,
        reused_index_oid: &BTreeSet<String>,
        deadline: Instant,
    ) -> Result<PersistedSnapshotFiles, SnapshotError> {
        let mut persisted = BTreeMap::new();
        let mut observed_modes = BTreeMap::new();
        let mut complete = true;
        let root_dir = if files.keys().any(|path| !reused_index_oid.contains(path)) {
            Some(
                crate::utils::beneath::open_root(&self.scope.worktree_root)
                    .map_err(|error| SnapshotError::Scan(ScanError::Io(error)))?,
            )
        } else {
            None
        };
        for (path, expected_oid) in files {
            if Instant::now() > deadline {
                complete = false;
                break;
            }
            if reused_index_oid.contains(path) {
                // ADR-BRL-04: blob existence was verified at scan time; reuse
                // the scan oid without a second full-file read / put_blob.
                persisted.insert(path.clone(), *expected_oid);
                continue;
            }
            let Some(root_dir) = root_dir.as_ref() else {
                complete = false;
                continue;
            };
            self.persist_reads.fetch_add(1, Ordering::Relaxed);
            match self.read_stable_file(root_dir, Path::new(path), deadline) {
                Ok((oid, bytes, mode)) if &oid == expected_oid => {
                    self.persist_put_blobs.fetch_add(1, Ordering::Relaxed);
                    put_blob(storage, &bytes)?;
                    persisted.insert(path.clone(), oid);
                    observed_modes.insert(path.clone(), mode);
                }
                Ok(_) | Err(ScanError::Unstable(_)) | Err(ScanError::Budget(_)) => {
                    complete = false;
                }
                Err(ScanError::Io(error)) if is_raced_or_symlink_rejection(&error) => {
                    complete = false;
                }
                Err(error) => return Err(SnapshotError::Scan(error)),
            }
        }
        Ok((persisted, observed_modes, complete))
    }

    fn read_stable_file(
        &self,
        root_dir: &fs::File,
        relative: &Path,
        deadline: Instant,
    ) -> Result<(ObjectHash, Vec<u8>, TreeItemMode), ScanError> {
        use std::io::Read as _;

        // DEFER-IN-01 / DEFER-IN-03 (issue #550): pin every parent directory via
        // no-follow `beneath` descriptors (including Windows `FILE_FLAG_OPEN_REPARSE_POINT`
        // + `FILE_ATTRIBUTE_REPARSE_POINT` detection) so symlink-to-file /
        // file-to-symlink / junction / parent directory replacement races cannot
        // follow outside the worktree, and bind entry kind, mode, content, and
        // OID from one consistent observation.
        let before = lstat_with_reparse_beneath(root_dir, relative)?;
        if before.raw.len > self.max_bytes {
            return Err(ScanError::Budget("file-size limit".to_string()));
        }
        let (bytes, mode) = if before.raw.is_symlink || before.is_reparse_point {
            let bytes = match crate::utils::beneath::read_symlink_beneath(root_dir, relative) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    // Unsupported Windows reparse tags (e.g. cloud placeholders)
                    // must fail closed without reading or descending into targets.
                    return Err(ScanError::Unstable(relative.to_path_buf()));
                }
                Err(error) => return Err(ScanError::Io(error)),
            };
            if bytes.len() as u64 > self.max_bytes {
                return Err(ScanError::Budget("file-size limit".to_string()));
            }
            if Instant::now() > deadline {
                return Err(ScanError::Budget(
                    "snapshot persistence timeout".to_string(),
                ));
            }
            let after = lstat_with_reparse_beneath(root_dir, relative)?;
            if after.raw.is_symlink != before.raw.is_symlink
                || after.is_reparse_point != before.is_reparse_point
                || before.raw.len != after.raw.len
                || before.raw.mtime_sec != after.raw.mtime_sec
                || before.raw.mtime_nsec != after.raw.mtime_nsec
            {
                return Err(ScanError::Unstable(relative.to_path_buf()));
            }
            (bytes, TreeItemMode::Link)
        } else if before.raw.is_file {
            let mut file = crate::utils::beneath::open_file_beneath_blocking(root_dir, relative)?;
            let opened_meta = file.metadata()?;
            if is_symlink_or_reparse_metadata(&opened_meta) {
                return Err(ScanError::Unstable(relative.to_path_buf()));
            }
            let opened_stat = crate::utils::beneath::RawLstat::from_metadata(&opened_meta)?;
            if opened_stat.len > self.max_bytes {
                return Err(ScanError::Budget("file-size limit".to_string()));
            }
            let opened_id = crate::utils::beneath::identity_for_file(&file)?;
            let cap = usize::try_from(opened_stat.len)
                .unwrap_or(0)
                .min(1024 * 1024);
            let mut bytes = Vec::with_capacity(cap);
            let limit = self.max_bytes.saturating_add(1);
            (&mut file).take(limit).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > self.max_bytes {
                return Err(ScanError::Budget("file-size limit".to_string()));
            }
            if Instant::now() > deadline {
                return Err(ScanError::Budget(
                    "snapshot persistence timeout".to_string(),
                ));
            }
            let after_id = crate::utils::beneath::entry_identity_beneath(root_dir, relative)?;
            let after = lstat_with_reparse_beneath(root_dir, relative)?;
            if after_id != opened_id
                || !after.raw.is_file
                || after.raw.is_symlink
                || after.is_reparse_point
                || opened_stat.len != after.raw.len
                || opened_stat.mtime_sec != after.raw.mtime_sec
                || opened_stat.mtime_nsec != after.raw.mtime_nsec
                || before.raw.len != after.raw.len
                || before.raw.mtime_sec != after.raw.mtime_sec
                || before.raw.mtime_nsec != after.raw.mtime_nsec
            {
                return Err(ScanError::Unstable(relative.to_path_buf()));
            }
            (bytes, regular_worktree_file_mode(&opened_meta))
        } else {
            return Err(ScanError::Unstable(relative.to_path_buf()));
        };
        let oid = ObjectHash::from_type_and_data(ObjectType::Blob, &bytes);
        Ok((oid, bytes, mode))
    }

    fn hash_file(&self, relative: &Path, deadline: Instant) -> Result<ObjectHash, ScanError> {
        // ADR-IN-01 / DEFER-IN-01 / DEFER-IN-03 (issue #550): inspect metadata
        // through a pinned worktree root descriptor without following any symlink
        // or Windows reparse point so static loops, dangling links, junctions,
        // and parent-component swaps fail safely while keeping worker hashing
        // and deadline enforcement intact.
        let root_dir = crate::utils::beneath::open_root(&self.scope.worktree_root)?;
        let before = lstat_with_reparse_beneath(&root_dir, relative)?;
        #[cfg(windows)]
        if before.is_reparse_point && !before.raw.is_symlink {
            let target = match crate::utils::beneath::read_symlink_beneath(&root_dir, relative) {
                Ok(target) => target,
                Err(error)
                    if is_raced_or_symlink_rejection(&error)
                        || error.kind() == io::ErrorKind::InvalidData =>
                {
                    return Err(ScanError::Unstable(relative.to_path_buf()));
                }
                Err(error) => return Err(ScanError::Io(error)),
            };
            if Instant::now() > deadline {
                return Err(ScanError::Budget("snapshot scan timeout".to_string()));
            }
            let after = lstat_with_reparse_beneath(&root_dir, relative)?;
            if !after.is_reparse_point
                || after.raw.is_symlink
                || before.raw.len != after.raw.len
                || before.raw.mtime_sec != after.raw.mtime_sec
                || before.raw.mtime_nsec != after.raw.mtime_nsec
            {
                return Err(ScanError::Unstable(relative.to_path_buf()));
            }
            return Ok(ObjectHash::from_type_and_data(ObjectType::Blob, &target));
        }
        let request = || IoRequest::FileBlobHash {
            path: path_to_bytes(relative),
            root: path_to_bytes(&self.scope.worktree_root),
            hash_kind: git_internal::hash::get_hash_kind().to_string(),
            root_session: 1,
        };
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(ScanError::Budget("snapshot scan timeout".to_string()));
        }
        let path_key = relative.as_os_str().to_string_lossy().as_bytes().to_vec();
        let events = if in_process_test_host() {
            // Library and test binaries intentionally cannot spawn the CLI
            // worker.  Keep the same WorktreeIo capability handler there;
            // the production CLI always uses the killable absolute-deadline
            // worker below.
            self.io
                .submit_in_process(request(), path_key, timeout)
                .map_err(|error| ScanError::Worker(format!("hash fallback: {error}")))?
        } else {
            self.io
                .submit_absolute(request(), path_key, timeout)
                .map_err(|error| match error {
                    ExecutorError::DeadlineExpired => {
                        ScanError::Budget("snapshot scan timeout".to_string())
                    }
                    other => ScanError::Worker(other.to_string()),
                })?
        };
        // A worker can acknowledge the request just before the shared scan
        // deadline. Without DoneHash the current file cannot enter the snapshot.
        if matches!(events.as_slice(), [IoEvent::Begin]) && Instant::now() >= deadline {
            return Err(ScanError::Budget("snapshot scan timeout".to_string()));
        }
        let hex_result = events
            .into_iter()
            .find_map(|event| match event {
                IoEvent::DoneHash { hex } => Some(unwrap_wire(hex)),
                _ => None,
            })
            .ok_or_else(|| ScanError::Worker("hash worker returned no result".to_string()))?;
        let hex = match hex_result {
            Ok(hex) => hex,
            Err(error) if is_raced_or_symlink_rejection(&error) => {
                return Err(ScanError::Io(error));
            }
            Err(error) if error.kind() == io::ErrorKind::Other => {
                match lstat_with_reparse_beneath(&root_dir, relative) {
                    Ok(now)
                        if now.is_reparse_point
                            || now.raw.is_symlink
                            || now.raw.is_dir
                            || !now.raw.is_file =>
                    {
                        return Err(ScanError::Unstable(relative.to_path_buf()));
                    }
                    Err(probe_err) if is_raced_or_symlink_rejection(&probe_err) => {
                        return Err(ScanError::Unstable(relative.to_path_buf()));
                    }
                    _ => return Err(ScanError::Io(error)),
                }
            }
            Err(error) => return Err(ScanError::Io(error)),
        };
        let after = lstat_with_reparse_beneath(&root_dir, relative)?;
        if before.raw.is_symlink != after.raw.is_symlink
            || before.is_reparse_point != after.is_reparse_point
            || before.raw.len != after.raw.len
            || before.raw.mtime_sec != after.raw.mtime_sec
            || before.raw.mtime_nsec != after.raw.mtime_nsec
        {
            return Err(ScanError::Unstable(relative.to_path_buf()));
        }
        crate::internal::object_format::parse_repo_oid(&hex)
            .map_err(|error| ScanError::Worker(error.to_string()))
    }
    fn list_visible_files(
        &self,
        index: &Index,
        deadline: Instant,
    ) -> Result<(Vec<PathBuf>, bool), ScanError> {
        let Some(gitlinks) = self.gitlink_boundaries(index, deadline) else {
            return Ok((Vec::new(), false));
        };
        if !self.gitlink_boundaries_unchanged(&gitlinks, deadline) {
            return Ok((Vec::new(), false));
        }
        let ignore_walk = ignore::BoundedIgnoreWalk::new(
            &self.scope.worktree_root,
            crate::internal::layer::ExclusionSnapshot::for_request(),
        );
        let mut files = Vec::new();
        let mut complete = true;
        let mut directories = VecDeque::from([PathBuf::new()]);
        while let Some(directory) = directories.pop_front() {
            if Instant::now() > deadline {
                return Ok((Vec::new(), false));
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                return Ok((Vec::new(), false));
            }
            let path_key = path_to_bytes(&directory);
            let request = || IoRequest::ReadDir {
                path: path_key.clone(),
                root: path_to_bytes(&self.scope.worktree_root),
                remaining: self.max_files.saturating_sub(files.len()),
                checkpoint_every: 32,
            };
            let events = if in_process_test_host() {
                self.io
                    .submit_in_process(request(), path_key, timeout)
                    .map_err(|error| ScanError::Worker(format!("readdir fallback: {error}")))?
            } else {
                self.io
                    .submit_absolute(request(), path_key, timeout)
                    .map_err(|error| ScanError::Worker(error.to_string()))?
            };
            for event in events {
                if Instant::now() >= deadline {
                    return Ok((Vec::new(), false));
                }
                match event {
                    IoEvent::RecordDirent(dirent) => {
                        let relative = directory.join(bytes_to_path(&dirent.name));
                        if gitlinks.contains_literal(&relative) {
                            continue;
                        }
                        if !gitlinks.is_empty() {
                            let identity = match self.entry_identity(&relative, deadline) {
                                Ok(identity) => identity,
                                Err(_) => {
                                    complete = false;
                                    continue;
                                }
                            };
                            match gitlinks.classify(identity) {
                                BoundaryMatch::Visible => {}
                                BoundaryMatch::Opaque => continue,
                                BoundaryMatch::Ambiguous => {
                                    complete = false;
                                    continue;
                                }
                            }
                        }
                        if !dirent.type_ok {
                            complete = false;
                            continue;
                        }
                        if relative.components().any(|component| {
                        matches!(component, std::path::Component::Normal(name) if name == ".git" || name == ".libra")
                    }) {
                        continue;
                    }
                        if dirent.is_dir {
                            let Some(ignored) = ignore_walk.should_ignore(
                                &relative,
                                IgnorePolicy::Respect,
                                index,
                                true,
                                deadline,
                            ) else {
                                return Ok((Vec::new(), false));
                            };
                            if !ignored {
                                directories.push_back(relative);
                            }
                        } else if relative.to_str().is_none() {
                            // Manifest paths are UTF-8 strings.  Preserve the
                            // legacy command's ability to operate when an
                            // unrelated untracked entry has non-UTF-8 bytes;
                            // such a path is outside the representable v2
                            // manifest and is deliberately omitted from this
                            // snapshot rather than lossy-converted to U+FFFD.
                        } else if dirent.is_file || dirent.is_symlink {
                            let Some(ignored) = ignore_walk.should_ignore(
                                &relative,
                                IgnorePolicy::Respect,
                                index,
                                false,
                                deadline,
                            ) else {
                                return Ok((Vec::new(), false));
                            };
                            if !ignored {
                                files.push(relative);
                            }
                        }
                        if files.len() >= self.max_files {
                            complete = false;
                            break;
                        }
                    }
                    IoEvent::RecordError { .. } => complete = false,
                    IoEvent::DoneReadDir { listing }
                        if listing.hit_cap
                            || listing.timed_out
                            || !listing.error_kinds.is_empty() =>
                    {
                        complete = false;
                    }
                    _ => {}
                }
            }
            if !complete && files.len() >= self.max_files {
                break;
            }
        }
        if Instant::now() >= deadline || !self.gitlink_boundaries_unchanged(&gitlinks, deadline) {
            return Ok((Vec::new(), false));
        }
        files.sort();
        Ok((files, complete))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IndexReadError {
    Symlink,
    NotRegularFile,
    TooLarge { limit: u64 },
    Io(String),
}

impl std::fmt::Display for IndexReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Symlink => write!(f, "symbolic-link index file is not supported"),
            Self::NotRegularFile => write!(f, "index path is not a regular file"),
            Self::TooLarge { limit } => {
                write!(f, "raw index byte limit ({limit} bytes)")
            }
            Self::Io(detail) => write!(f, "{detail}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexFingerprint {
    present: bool,
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
    content_sha256: [u8; 32],
}

#[derive(Debug)]
pub(super) struct OpenedIndex {
    pub(super) bytes: Vec<u8>,
    pub(super) len: u64,
    pub(super) modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    content_sha256: [u8; 32],
}

impl OpenedIndex {
    fn has_length_mismatch(&self) -> bool {
        self.bytes.len() as u64 != self.len
    }

    fn fingerprint(&self) -> IndexFingerprint {
        IndexFingerprint {
            present: true,
            len: self.len,
            modified: self.modified,
            #[cfg(unix)]
            dev_ino: Some((self.dev, self.ino)),
            content_sha256: self.content_sha256,
        }
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn index_fingerprint(opened: Option<&OpenedIndex>) -> IndexFingerprint {
    match opened {
        Some(opened) => opened.fingerprint(),
        None => IndexFingerprint {
            present: false,
            len: 0,
            modified: None,
            #[cfg(unix)]
            dev_ino: None,
            content_sha256: sha256_bytes(&[]),
        },
    }
}

fn index_snapshots_consistent(
    before: &IndexFingerprint,
    before_len_mismatch: bool,
    after: &IndexFingerprint,
    after_len_mismatch: bool,
) -> bool {
    !before_len_mismatch && !after_len_mismatch && before == after
}

fn index_facet_matches_captured_index(
    index_capture: Option<&super::FacetCapture>,
    expected_present: bool,
    expected_raw_index_oid: ObjectHash,
) -> bool {
    let Some(capture) = index_capture else {
        return false;
    };
    let facet_present = capture
        .meta
        .get("present")
        .and_then(serde_json::Value::as_bool);
    match (expected_present, facet_present, capture.payload_oid) {
        (true, Some(true), Some(oid)) => oid == expected_raw_index_oid,
        (false, Some(false), Some(oid)) => oid == expected_raw_index_oid,
        (false, Some(false), None) => true,
        _ => false,
    }
}

#[cfg(unix)]
fn is_nofollow_symlink_error(err: &io::Error) -> bool {
    match err.raw_os_error() {
        Some(libc::ELOOP) => true,
        #[cfg(target_os = "freebsd")]
        Some(libc::EMLINK) => true,
        #[cfg(target_os = "netbsd")]
        Some(libc::EFTYPE) => true,
        _ => false,
    }
}

#[cfg(unix)]
fn clear_nonblocking_flag(file: &fs::File) -> Result<(), IndexReadError> {
    use std::os::fd::AsRawFd;

    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid, verified regular-file descriptor owned by `file`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(IndexReadError::Io(io::Error::last_os_error().to_string()));
    }
    if (flags & libc::O_NONBLOCK) != 0 {
        // SAFETY: `fd` remains owned by `file` and only descriptor status flags are updated.
        let rc = unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(IndexReadError::Io(io::Error::last_os_error().to_string()));
        }
    }
    Ok(())
}

#[cfg(windows)]
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
#[cfg(windows)]
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

struct NofollowStat {
    raw: crate::utils::beneath::RawLstat,
    is_reparse_point: bool,
    /// Windows NTFS change time. Unlike creation time, it advances on content
    /// or metadata edits, so a same-size edit with restored mtime still fails
    /// the stat short-circuit.
    #[cfg(windows)]
    change_time: Option<SystemTime>,
}

fn is_symlink_or_reparse_metadata(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink()
            || (metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct SnapshotReparseOrEscapeError(&'static str);

#[cfg(windows)]
impl std::fmt::Display for SnapshotReparseOrEscapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

#[cfg(windows)]
impl std::error::Error for SnapshotReparseOrEscapeError {}

#[cfg(windows)]
fn is_snapshot_reparse_or_escape_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<SnapshotReparseOrEscapeError>())
}

#[cfg(windows)]
fn windows_final_path_name(file: &fs::File) -> io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};

    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_DOS},
    };

    let handle = file.as_raw_handle() as HANDLE;
    let mut buf = vec![0u16; 1024];
    let len = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_DOS)
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) >= buf.len() {
        buf.resize(len as usize + 1, 0);
        let len = unsafe {
            GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_DOS)
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(len as usize);
    } else {
        buf.truncate(len as usize);
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

#[cfg(windows)]
fn windows_file_change_time(file: &fs::File) -> io::Result<SystemTime> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx},
    };

    let mut basic = std::mem::MaybeUninit::<FILE_BASIC_INFO>::zeroed();
    // SAFETY: `file` is live and `basic` is correctly sized writable storage.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileBasicInfo,
            basic.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful query initialized the whole FILE_BASIC_INFO.
    let change_time = unsafe { basic.assume_init() }.ChangeTime;
    if change_time < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative Windows file change time",
        ));
    }
    let ticks = change_time as u64;
    const WINDOWS_TO_UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;
    let seconds = (ticks / 10_000_000)
        .checked_sub(WINDOWS_TO_UNIX_EPOCH_SECONDS)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows file change time predates the Unix epoch",
            )
        })?;
    let nanos = ((ticks % 10_000_000) * 100) as u32;
    Ok(UNIX_EPOCH + Duration::new(seconds, nanos))
}

#[cfg(windows)]
fn windows_path_is_beneath(candidate: &Path, root: &Path) -> bool {
    let candidate = util::strip_verbatim_prefix(candidate);
    let root = util::strip_verbatim_prefix(root);
    if candidate.as_os_str().eq_ignore_ascii_case(root.as_os_str()) {
        return true;
    }
    let candidate_str = candidate.to_string_lossy();
    let root_str = root.to_string_lossy();
    if candidate_str.len() <= root_str.len() {
        return false;
    }
    let Some(prefix) = candidate_str.as_bytes().get(..root_str.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(root_str.as_bytes()) {
        return false;
    }
    matches!(
        candidate_str.as_bytes().get(root_str.len()),
        Some(&b'\\') | Some(&b'/')
    )
}

#[cfg(windows)]
fn assert_windows_handle_beneath(child: &fs::File, root_path: &Path) -> io::Result<()> {
    let child_path = windows_final_path_name(child)?;
    if !windows_path_is_beneath(&child_path, root_path) {
        return Err(io::Error::other(SnapshotReparseOrEscapeError(
            "beneath open escaped the repository root",
        )));
    }
    Ok(())
}

#[cfg(windows)]
const MAX_CACHED_PARENT_DIRS: usize = 256;

struct LstatDirCache<'a> {
    // Borrowing the root ties `root_path` and cached parents to this exact handle.
    root_dir: &'a fs::File,
    #[cfg(windows)]
    root_path: Option<PathBuf>,
    // Directory pins omit FILE_SHARE_DELETE and reject reparse points, so a cached
    // parent cannot be renamed, deleted, or swapped while the cache is alive.
    #[cfg(windows)]
    parents: std::collections::HashMap<PathBuf, (fs::File, PathBuf)>,
    #[cfg(windows)]
    max_cached_parent_dirs: usize,
}

impl<'a> LstatDirCache<'a> {
    fn new(root_dir: &'a fs::File) -> Self {
        Self {
            root_dir,
            #[cfg(windows)]
            root_path: None,
            #[cfg(windows)]
            parents: std::collections::HashMap::new(),
            #[cfg(windows)]
            max_cached_parent_dirs: MAX_CACHED_PARENT_DIRS,
        }
    }

    #[cfg(all(windows, test))]
    fn with_capacity(root_dir: &'a fs::File, max_cached_parent_dirs: usize) -> Self {
        Self {
            root_dir,
            root_path: None,
            parents: std::collections::HashMap::new(),
            max_cached_parent_dirs,
        }
    }

    #[cfg(windows)]
    fn lstat(&mut self, relative: &Path) -> io::Result<NofollowStat> {
        lstat_windows_with_reparse_beneath(self.root_dir, relative, Some(self))
    }

    #[cfg(not(windows))]
    fn lstat(&self, relative: &Path) -> io::Result<NofollowStat> {
        lstat_with_reparse_beneath(self.root_dir, relative)
    }
}

fn lstat_with_reparse_beneath(root_dir: &fs::File, relative: &Path) -> io::Result<NofollowStat> {
    #[cfg(not(windows))]
    {
        let raw = crate::utils::beneath::lstat_beneath(root_dir, relative)?;
        let is_reparse_point = raw.is_symlink;
        Ok(NofollowStat {
            raw,
            is_reparse_point,
        })
    }
    #[cfg(windows)]
    {
        lstat_windows_with_reparse_beneath(root_dir, relative, None)
    }
}

#[cfg(windows)]
fn windows_lstat_parts(relative: &Path) -> io::Result<(Option<&Path>, &std::ffi::OsStr)> {
    use std::path::Component;

    if relative.is_absolute() || relative.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path must be worktree-relative",
        ));
    }
    for component in relative.components() {
        match component {
            Component::CurDir | Component::Normal(_) => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path must not contain '..' or a prefix",
                ));
            }
        }
    }
    let parent = relative
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != Path::new("."));
    let name = relative.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath lstat missing file name",
        )
    })?;
    Ok((parent, name))
}

#[cfg(windows)]
fn windows_parent_cache_key(parent: &Path) -> PathBuf {
    use std::path::Component;

    // `relative` was validated to contain only CurDir/Normal components;
    // rebuilding from Normal components canonicalizes `.` and separator
    // spellings into one cache key.
    let mut key = PathBuf::new();
    for component in parent.components() {
        if let Component::Normal(part) = component {
            key.push(part);
        }
    }
    key
}

#[cfg(windows)]
fn open_windows_lstat_leaf(leaf_path: &Path, root_path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
    };

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(leaf_path)?;
    assert_windows_handle_beneath(&file, root_path)?;
    Ok(file)
}

#[cfg(windows)]
fn windows_nofollow_stat_from_file(file: &fs::File) -> io::Result<NofollowStat> {
    let meta = file.metadata()?;
    let is_reparse_point = is_symlink_or_reparse_metadata(&meta);
    let raw = crate::utils::beneath::RawLstat::from_metadata(&meta)?;
    let change_time = windows_file_change_time(file).ok();
    Ok(NofollowStat {
        raw,
        is_reparse_point,
        change_time,
    })
}

#[cfg(windows)]
fn lstat_windows_with_reparse_beneath(
    root_dir: &fs::File,
    relative: &Path,
    cache: Option<&mut LstatDirCache<'_>>,
) -> io::Result<NofollowStat> {
    let (parent, name) = windows_lstat_parts(relative)?;

    if let Some(cache) = cache {
        if cache.root_path.is_none() {
            cache.root_path = Some(windows_final_path_name(cache.root_dir)?);
        }
        let leaf_path = match parent {
            None => cache
                .root_path
                .as_deref()
                .ok_or_else(|| io::Error::other("cached Windows root path is unavailable"))?
                .join(name),
            Some(parent) => {
                let key = windows_parent_cache_key(parent);
                if let Some((_, dir_path)) = cache.parents.get(&key) {
                    dir_path.join(name)
                } else {
                    let dir = crate::utils::beneath::open_beneath(cache.root_dir, parent)?;
                    let dir_path = windows_final_path_name(&dir)?;
                    let leaf_path = dir_path.join(name);
                    if cache.parents.len() >= cache.max_cached_parent_dirs {
                        cache.parents.clear();
                    }
                    cache.parents.insert(key, (dir, dir_path));
                    leaf_path
                }
            }
        };
        let root_path = cache
            .root_path
            .as_deref()
            .ok_or_else(|| io::Error::other("cached Windows root path is unavailable"))?;
        let file = open_windows_lstat_leaf(&leaf_path, root_path)?;
        return windows_nofollow_stat_from_file(&file);
    }

    let root_path = windows_final_path_name(root_dir)?;
    let mut dir = None;
    let leaf_path = match parent {
        None => root_path.join(name),
        Some(parent) => {
            let opened = crate::utils::beneath::open_beneath(root_dir, parent)?;
            let dir_path = windows_final_path_name(&opened)?;
            let leaf_path = dir_path.join(name);
            dir = Some(opened);
            leaf_path
        }
    };
    let file = open_windows_lstat_leaf(&leaf_path, &root_path)?;
    drop(dir);
    windows_nofollow_stat_from_file(&file)
}

fn open_index_file_nofollow(index_path: &Path) -> Result<Option<fs::File>, IndexReadError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(index_path)
        {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) if is_nofollow_symlink_error(&err) => Err(IndexReadError::Symlink),
            Err(err) if matches!(err.raw_os_error(), Some(libc::EISDIR) | Some(libc::ENXIO)) => {
                Err(IndexReadError::NotRegularFile)
            }
            Err(err) => Err(IndexReadError::Io(err.to_string())),
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(index_path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(IndexReadError::Io(err.to_string())),
        };
        let meta = file
            .metadata()
            .map_err(|err| IndexReadError::Io(err.to_string()))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(IndexReadError::Symlink);
        }
        Ok(Some(file))
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = index_path;
        Err(IndexReadError::Io(
            "safe no-follow index loading is unsupported on this platform".to_string(),
        ))
    }
}

/// Open `index_path` without following symlinks or reparse points and without
/// blocking on FIFOs, validate that the open handle is a regular file within
/// `max_bytes`, and read its raw bytes + stat metadata from that exact handle.
pub(super) fn read_index_nofollow_bounded(
    index_path: &Path,
    max_bytes: u64,
) -> Result<Option<OpenedIndex>, IndexReadError> {
    let Some(file) = open_index_file_nofollow(index_path)? else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|err| IndexReadError::Io(err.to_string()))?;
    if !meta.is_file() {
        return Err(IndexReadError::NotRegularFile);
    }
    let len = meta.len();
    if len > max_bytes {
        return Err(IndexReadError::TooLarge { limit: max_bytes });
    }
    let modified = meta.modified().ok();
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(unix)]
    clear_nonblocking_flag(&file)?;

    let initial_cap = usize::try_from(len.min(1024 * 1024)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| IndexReadError::Io(err.to_string()))?;
    if (bytes.len() as u64) > max_bytes {
        return Err(IndexReadError::TooLarge { limit: max_bytes });
    }
    let content_sha256 = sha256_bytes(&bytes);
    Ok(Some(OpenedIndex {
        bytes,
        len,
        modified,
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        content_sha256,
    }))
}

/// Parse a Git index strictly from already-read raw bytes via a private
/// temporary file so `.libra/index` is never reopened by path.
///
/// Returns `Ok(None)` when the bytes fail index decoding so callers can
/// preserve raw bytes and downgrade completeness to `Completeness::Partial`.
fn parse_index_from_bytes(bytes: &[u8]) -> Result<Option<Index>, IndexReadError> {
    use std::io::Write as _;

    let mut tmp = tempfile::Builder::new()
        .prefix(".libra-op-idx-")
        .tempfile()
        .map_err(|err| {
            IndexReadError::Io(format!("failed to create temporary index file: {err}"))
        })?;
    tmp.write_all(bytes).map_err(|err| {
        IndexReadError::Io(format!("failed to write temporary index file: {err}"))
    })?;
    tmp.flush().map_err(|err| {
        IndexReadError::Io(format!("failed to flush temporary index file: {err}"))
    })?;

    match Index::from_file(tmp.path()) {
        Ok(index) => Ok(Some(index)),
        Err(_) => Ok(None),
    }
}

fn put_blob(storage: &ClientStorage, bytes: &[u8]) -> Result<ObjectHash, SnapshotError> {
    let oid = ObjectHash::from_type_and_data(ObjectType::Blob, bytes);
    put_content_addressed_object(storage, &oid, bytes, ObjectType::Blob, "blob")?;
    Ok(oid)
}

/// Inputs shared across one scan's ADR-BRL-04 short-circuit checks.
struct ShortCircuitCtx<'a> {
    index: &'a Index,
    index_file_mtime: Option<SystemTime>,
    autocrlf: bool,
    worktree_root: &'a Path,
    storage: &'a ClientStorage,
}

fn try_reuse_index_oid_with_stat(
    ctx: &ShortCircuitCtx<'_>,
    key: &str,
    relative: &Path,
    stat: &NofollowStat,
) -> Result<Option<ObjectHash>, ScanError> {
    let Some(entry) = ctx.index.get(key, 0) else {
        return Ok(None);
    };
    if entry.flags.stage != 0 {
        return Ok(None);
    }
    // Only regular files: symlinks, Windows reparse points, and gitlinks
    // always hash (G5/G6 equivalence still holds because both short-circuit
    // modes take the hash path).
    if !is_regular_index_mode(entry.mode) {
        return Ok(None);
    }
    if stat.is_reparse_point || stat.raw.is_symlink || stat.raw.is_dir || !stat.raw.is_file {
        return Ok(None);
    }
    let (ctime, mtime) = raw_lstat_stat_times(&stat.raw);
    if stat_diff::index_entry_stat_differs(entry, ctime, mtime, stat.raw.len, ctx.index_file_mtime)
    {
        return Ok(None);
    }
    #[cfg(windows)]
    if let (Some(index_mtime), Some(change_time)) = (ctx.index_file_mtime, stat.change_time) {
        if change_time >= index_mtime {
            return Ok(None);
        }
    } else {
        return Ok(None);
    }
    if path_has_content_conversion(relative, ctx.worktree_root, ctx.autocrlf) {
        return Ok(None);
    }
    match ctx.storage.exist_checked(&entry.hash) {
        Ok(true) => Ok(Some(entry.hash)),
        Ok(false) => Ok(None),
        Err(error) => Err(ScanError::Io(io::Error::other(error.to_string()))),
    }
}

fn is_regular_index_mode(mode: u32) -> bool {
    mode & 0o170000 == 0o100000
}

fn system_time_from_parts(seconds: i64, nanos: i64) -> SystemTime {
    if seconds < 0 {
        return UNIX_EPOCH;
    }
    let nanos = u32::try_from(nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)
        .unwrap_or(0);
    UNIX_EPOCH + Duration::new(seconds as u64, nanos)
}

fn raw_lstat_stat_times(stat: &crate::utils::beneath::RawLstat) -> (SystemTime, SystemTime) {
    (
        system_time_from_parts(stat.ctime_sec, stat.ctime_nsec),
        system_time_from_parts(stat.mtime_sec, stat.mtime_nsec),
    )
}

/// Fail-closed conversion gate (ADR-BRL-04): any autocrlf, text/eol/filter/
/// working-tree-encoding/ident attribute, LFS path, or unprovable worktree
/// attribute context forces the hash path.
fn path_has_content_conversion(relative: &Path, worktree_root: &Path, autocrlf: bool) -> bool {
    if autocrlf {
        return true;
    }
    // LFS via the pinned-root beneath API (does not require process cwd).
    match crate::utils::beneath::open_root(worktree_root) {
        Ok(root) => {
            match attributes::is_lfs_tracked_beneath_session(worktree_root, &root, relative, None) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return true,
            }
        }
        Err(_) => return true,
    }
    // Remaining conversion attrs need a workdir that matches this pin.
    // If we cannot prove the process workdir is this worktree, fail closed.
    let Ok(workdir) = util::try_working_dir() else {
        return true;
    };
    let Ok(workdir_canon) = workdir.canonicalize() else {
        return true;
    };
    let Ok(root_canon) = worktree_root.canonicalize() else {
        return true;
    };
    if workdir_canon != root_canon {
        return true;
    }
    const CONVERSION_ATTRS: &[&str] = &["text", "eol", "filter", "working-tree-encoding", "ident"];
    for attr in CONVERSION_ATTRS {
        match attributes::attribute_state_for_path(attr, relative) {
            Some(AttributeState::Set | AttributeState::Value(_)) => return true,
            Some(AttributeState::Unset | AttributeState::Unspecified) | None => {}
        }
    }
    false
}

/// Store an immutable content-addressed object without repairing or replacing
/// a pre-existing payload. A matching object is already complete; a mismatch
/// is repository corruption and must stay visible to the caller.
fn path_has_symlink_leading_component(workdir: &Path, relative: &Path) -> bool {
    let Some(parent) = relative.parent() else {
        return false;
    };
    let mut current = workdir.to_path_buf();
    for component in parent.components() {
        current.push(component);
        if fs::symlink_metadata(&current).is_ok_and(|meta| is_symlink_or_reparse_metadata(&meta)) {
            return true;
        }
    }
    false
}

fn put_content_addressed_object(
    storage: &ClientStorage,
    oid: &ObjectHash,
    bytes: &[u8],
    object_type: ObjectType,
    kind: &str,
) -> Result<(), SnapshotError> {
    match storage.exist_checked(oid) {
        Ok(true) => {
            let existing = storage.get(oid).map_err(|error| {
                SnapshotError::Object(format!("failed to load {kind} object {oid}: {error}"))
            })?;
            if existing != bytes {
                return Err(SnapshotError::Object(format!(
                    "existing {kind} object {oid} has different content"
                )));
            }
            Ok(())
        }
        Ok(false) => {
            storage
                .put(oid, bytes, object_type)
                .map_err(|error| SnapshotError::Object(error.to_string()))?;
            Ok(())
        }
        Err(error) => Err(SnapshotError::Object(format!(
            "failed to read {kind} object {oid}: {error}"
        ))),
    }
}

#[derive(Default)]
struct TreeNode {
    entries: BTreeMap<String, (TreeItemMode, ObjectHash)>,
    directories: BTreeMap<String, TreeNode>,
}

fn tree_from_index(storage: &ClientStorage, index: &Index) -> Result<ObjectHash, SnapshotError> {
    let mut root = TreeNode::default();
    for entry in index.tracked_entries(0) {
        insert_tree_path(&mut root, &entry.name, index_mode(entry.mode), entry.hash)?;
    }
    write_tree_node(storage, root)
}

fn is_raced_or_symlink_rejection(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::NotFound
        || error.kind() == io::ErrorKind::NotADirectory
        || crate::utils::beneath::is_beneath_reparse_or_escape_error(error)
    {
        return true;
    }
    #[cfg(windows)]
    if is_snapshot_reparse_or_escape_error(error)
        || matches!(
            error.raw_os_error(),
            Some(267) | Some(1920) | Some(1921) | Some(4390) | Some(4392) | Some(4393)
        )
    {
        return true;
    }
    #[cfg(unix)]
    if is_nofollow_symlink_error(error)
        || matches!(
            error.raw_os_error(),
            Some(libc::EXDEV) | Some(libc::ENOTDIR) | Some(libc::EISDIR)
        )
    {
        return true;
    }
    false
}

fn tree_item_mode_from_stat(stat: &NofollowStat) -> TreeItemMode {
    if stat.is_reparse_point || stat.raw.is_symlink {
        TreeItemMode::Link
    } else {
        #[cfg(unix)]
        {
            if stat.raw.mode & 0o111 != 0 {
                TreeItemMode::BlobExecutable
            } else {
                TreeItemMode::Blob
            }
        }
        #[cfg(not(unix))]
        {
            TreeItemMode::Blob
        }
    }
}

fn tree_from_working_copy(
    storage: &ClientStorage,
    index: &Index,
    tracked: &BTreeMap<String, ObjectHash>,
    tracked_modes: &BTreeMap<String, TreeItemMode>,
    untracked: &BTreeMap<String, ObjectHash>,
    untracked_modes: &BTreeMap<String, TreeItemMode>,
    root_path: &Path,
) -> Result<ObjectHash, SnapshotError> {
    let mut root = TreeNode::default();
    let pinned_root = if untracked
        .keys()
        .any(|name| !untracked_modes.contains_key(name))
    {
        crate::utils::beneath::open_root(root_path).ok()
    } else {
        None
    };
    for (name, oid) in tracked {
        let mode = tracked_modes
            .get(name)
            .copied()
            .or_else(|| {
                index
                    .tracked_entries(0)
                    .into_iter()
                    .find(|entry| entry.name == *name)
                    .map(|entry| index_mode(entry.mode))
            })
            .unwrap_or(TreeItemMode::Blob);
        insert_tree_path(&mut root, name, mode, *oid)?;
    }
    {
        let mut lstat_cache = pinned_root.as_ref().map(LstatDirCache::new);
        for (name, oid) in untracked {
            let mode = untracked_modes
                .get(name)
                .copied()
                .or_else(|| {
                    lstat_cache
                        .as_mut()
                        .and_then(|cache| cache.lstat(Path::new(name)).ok())
                        .map(|stat| tree_item_mode_from_stat(&stat))
                })
                .unwrap_or(TreeItemMode::Blob);
            insert_tree_path(&mut root, name, mode, *oid)?;
        }
    }
    drop(pinned_root);
    write_tree_node(storage, root)
}

#[cfg(test)]
fn untracked_tree_item_mode(metadata: &fs::Metadata) -> TreeItemMode {
    if is_symlink_or_reparse_metadata(metadata) {
        TreeItemMode::Link
    } else {
        regular_worktree_file_mode(metadata)
    }
}

#[cfg(unix)]
fn regular_worktree_file_mode(metadata: &fs::Metadata) -> TreeItemMode {
    use std::os::unix::fs::PermissionsExt;

    if metadata.permissions().mode() & 0o111 != 0 {
        TreeItemMode::BlobExecutable
    } else {
        TreeItemMode::Blob
    }
}

#[cfg(not(unix))]
fn regular_worktree_file_mode(_metadata: &fs::Metadata) -> TreeItemMode {
    TreeItemMode::Blob
}

fn index_mode(mode: u32) -> TreeItemMode {
    match mode & 0o170000 {
        0o120000 => TreeItemMode::Link,
        0o160000 => TreeItemMode::Commit,
        _ if mode & 0o111 != 0 => TreeItemMode::BlobExecutable,
        _ => TreeItemMode::Blob,
    }
}

fn insert_tree_path(
    node: &mut TreeNode,
    path: &str,
    mode: TreeItemMode,
    oid: ObjectHash,
) -> Result<(), SnapshotError> {
    let mut components = path.split('/').filter(|component| !component.is_empty());
    let Some(first) = components.next() else {
        return Err(SnapshotError::Object("tree path is empty".to_string()));
    };
    let rest = components.collect::<Vec<_>>();
    if rest.is_empty() {
        if node.directories.contains_key(first) {
            return Err(SnapshotError::Object(format!(
                "tree path conflicts with directory '{path}'"
            )));
        }
        node.entries.insert(first.to_string(), (mode, oid));
        return Ok(());
    }
    if node.entries.contains_key(first) {
        return Err(SnapshotError::Object(format!(
            "tree path conflicts with file '{first}'"
        )));
    }
    let child = node.directories.entry(first.to_string()).or_default();
    insert_tree_path(child, &rest.join("/"), mode, oid)
}

fn write_tree_node(storage: &ClientStorage, node: TreeNode) -> Result<ObjectHash, SnapshotError> {
    let mut items = Vec::with_capacity(node.entries.len() + node.directories.len());
    for (name, (mode, oid)) in node.entries {
        items.push(TreeItem::new(mode, oid, name));
    }
    for (name, child) in node.directories {
        let oid = write_tree_node(storage, child)?;
        items.push(TreeItem::new(TreeItemMode::Tree, oid, name));
    }
    items.sort_by_key(|item| {
        let mut key = item.name.as_bytes().to_vec();
        if item.mode == TreeItemMode::Tree {
            key.push(b'/');
        }
        key
    });
    let bytes = items
        .iter()
        .flat_map(|item| item.to_data())
        .collect::<Vec<_>>();
    let oid = ObjectHash::from_type_and_data(ObjectType::Tree, &bytes);
    put_content_addressed_object(storage, &oid, &bytes, ObjectType::Tree, "tree")?;
    Ok(oid)
}

fn workspace_id(scope: &PinnedRequestScope) -> String {
    scope
        .scope
        .worktree_id()
        .map(str::to_string)
        .unwrap_or_else(|| "main".to_string())
}

async fn read_head(scope: &PinnedRequestScope) -> Result<HeadState, SnapshotError> {
    use crate::internal::{
        branch::BranchStoreError, db::get_db_conn_instance_for_path, head::Head,
    };

    let backend =
        crate::storage::runtime::detect_repo_backend(&scope.storage).map_err(|error| {
            io::Error::other(format!(
                "cannot detect repository backend for worktree '{}': {error}",
                scope.worktree_root.display()
            ))
        })?;
    let head = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                .await
                .map_err(|error| {
                    io::Error::other(format!(
                        "cannot open repository store '{}' to read HEAD for worktree '{}': {error}",
                        scope.storage.display(),
                        scope.worktree_root.display()
                    ))
                })?;
            Head::current_for_scope_result_with_store(&*store, &scope.scope)
                .await
                .map_err(|error| {
                    let kind = match &error {
                        BranchStoreError::Corrupt { .. } => io::ErrorKind::InvalidData,
                        _ => io::ErrorKind::Other,
                    };
                    io::Error::new(
                        kind,
                        format!(
                            "cannot read authoritative HEAD for worktree '{}' from repository store '{}': {error}",
                            scope.worktree_root.display(),
                            scope.storage.display()
                        ),
                    )
                })?
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let path = scope.storage.join(crate::utils::util::DATABASE);
            let db = get_db_conn_instance_for_path(&path)
                .await
                .map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!(
                            "cannot open repository database '{}' to read HEAD for worktree '{}': {error}",
                            path.display(),
                            scope.worktree_root.display()
                        ),
                    )
                })?;
            Head::current_for_scope_result_with_conn(&db, &scope.scope)
                .await
                .map_err(|error| {
                    let kind = match &error {
                        BranchStoreError::Corrupt { .. } => io::ErrorKind::InvalidData,
                        _ => io::ErrorKind::Other,
                    };
                    io::Error::new(
                        kind,
                        format!(
                            "cannot read authoritative HEAD for worktree '{}' from repository database '{}': {error}",
                            scope.worktree_root.display(),
                            path.display()
                        ),
                    )
                })?
        }
    };
    Ok(match head {
        Head::Branch(name) => HeadState::Symbolic {
            reference: format!("refs/heads/{name}"),
        },
        Head::Detached(oid) => HeadState::Detached { oid },
    })
}

#[cfg(test)]
mod gitlink_tests;

#[cfg(test)]
mod head_tests;

#[cfg(test)]
mod ignore_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use git_internal::errors::GitError;
    use serial_test::serial;

    use super::*;
    use crate::utils::storage::Storage;

    struct ReadFail;

    #[async_trait::async_trait]
    impl Storage for ReadFail {
        async fn get(&self, _hash: &ObjectHash) -> Result<(Vec<u8>, ObjectType), GitError> {
            Err(GitError::IOError(std::io::Error::other(
                "simulated probe outage",
            )))
        }

        async fn put(
            &self,
            _hash: &ObjectHash,
            _data: &[u8],
            _obj_type: ObjectType,
        ) -> Result<String, GitError> {
            unreachable!("snapshot read-failure test must not store")
        }

        async fn exist(&self, _hash: &ObjectHash) -> bool {
            false
        }

        async fn search(&self, _prefix: &str) -> Vec<ObjectHash> {
            Vec::new()
        }

        async fn exist_checked(&self, _hash: &ObjectHash) -> Result<bool, GitError> {
            Err(GitError::IOError(std::io::Error::other(
                "simulated probe outage",
            )))
        }
    }

    #[test]
    fn snapshot_storage_read_error_does_not_write() {
        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[4; 20]);
        let storage =
            ClientStorage::from_test_storage(Arc::new(ReadFail), std::path::PathBuf::new());
        let error =
            put_content_addressed_object(&storage, &hash, b"payload", ObjectType::Blob, "blob")
                .expect_err("a read failure must not store");
        assert!(
            matches!(error, SnapshotError::Object(_)),
            "unexpected error: {error}"
        );
        let rendered = error.to_string();
        assert!(
            rendered.contains("simulated probe outage"),
            "read failure must keep the storage error: {rendered}"
        );
        assert!(
            !rendered.contains("different content"),
            "read failure must not be reported as a content mismatch: {rendered}"
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn snapshot_index_reuse_read_error_does_not_fall_through() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        crate::utils::test::setup_with_new_libra_in(tmp.path()).await;
        let relative = Path::new("same.txt");
        let path = tmp.path().join(relative);
        std::fs::write(&path, b"same").expect("write");
        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[4; 20]);
        let entry = IndexEntry::new_from_file(relative, hash, tmp.path()).expect("entry");
        let mut index = Index::new();
        index.add(entry);
        let storage =
            ClientStorage::from_test_storage(Arc::new(ReadFail), std::path::PathBuf::new());
        let metadata = std::fs::symlink_metadata(&path).expect("meta");
        let stat = NofollowStat {
            raw: crate::utils::beneath::RawLstat::from_metadata(&metadata).expect("raw lstat"),
            is_reparse_point: is_symlink_or_reparse_metadata(&metadata),
            #[cfg(windows)]
            change_time: Some(UNIX_EPOCH),
        };
        let error = try_reuse_index_oid_with_stat(
            &ShortCircuitCtx {
                index: &index,
                index_file_mtime: Some(
                    std::time::SystemTime::now() + std::time::Duration::from_secs(30),
                ),
                autocrlf: false,
                worktree_root: tmp.path(),
                storage: &storage,
            },
            "same.txt",
            relative,
            &stat,
        )
        .expect_err("a read failure must not fall through as a missing object");
        let rendered = error.to_string();
        assert!(matches!(error, ScanError::Io(_)), "{rendered}");
        assert!(
            rendered.contains("simulated probe outage"),
            "read failure must keep the storage error: {rendered}"
        );
    }

    #[test]
    fn cargo_test_harness_paths_use_the_in_process_capability_seam() {
        assert!(is_cargo_test_harness_executable(Path::new(
            "/work/target/debug/deps/op_undo_redo-abc123"
        )));
        assert!(is_cargo_test_harness_executable(Path::new(
            "/work/target/debug/build/libra/abc123/out/op_undo_redo"
        )));
        assert!(!is_cargo_test_harness_executable(Path::new(
            "/work/target/debug/libra"
        )));
        assert!(!is_cargo_test_harness_executable(Path::new(
            "/usr/local/bin/libra"
        )));
    }

    include!("snapshot/stat_short_circuit_tests.rs");

    /// M-BATCH B4: snapshot object writes publish their markers through the
    /// batch interface — one generation lock for the whole batch, not one per
    /// object.
    #[tokio::test]
    async fn snapshot_object_writes_publish_markers_in_batches() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        // A real repository database makes the batch key resolve (the key is
        // the db path, derived from the storage base path).
        let db_path = temp.path().join(crate::utils::util::DATABASE);
        let db_conn = crate::internal::db::create_database(
            db_path
                .to_str()
                .expect("temporary database path should be UTF-8"),
        )
        .await
        .expect("create database");
        crate::internal::config::ConfigKv::set_with_conn(
            &db_conn,
            "libra.repoid",
            "snap-batch",
            false,
        )
        .await
        .expect("set repo id");
        let objects = temp.path().join("objects");
        let storage = ClientStorage::try_init_local(objects).expect("storage");
        #[cfg(debug_assertions)]
        let before = crate::utils::client_storage::batched_marker_publication_count(&db_path);
        storage.begin_object_index_batch();
        for index in 0..10u32 {
            let oid =
                ObjectHash::from_type_and_data(ObjectType::Blob, format!("s{index}").as_bytes());
            put_content_addressed_object(
                &storage,
                &oid,
                format!("snapshot payload {index}").as_bytes(),
                ObjectType::Blob,
                "blob",
            )
            .expect("store snapshot object");
        }
        storage
            .end_object_index_batch()
            .expect("flush snapshot batch");
        #[cfg(debug_assertions)]
        assert_eq!(
            crate::utils::client_storage::batched_marker_publication_count(&db_path) - before,
            1,
            "the snapshot batch must publish under a single batch publication"
        );
        ClientStorage::wait_for_background_tasks();
    }

    #[test]
    fn untracked_regular_file_is_a_blob() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("plain.txt");
        fs::write(&path, b"plain").expect("write regular file");

        let metadata = fs::symlink_metadata(path).expect("read regular file metadata");
        assert_eq!(untracked_tree_item_mode(&metadata), TreeItemMode::Blob);
    }

    #[cfg(unix)]
    #[test]
    fn untracked_executable_file_preserves_execute_bit() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let path = temp.path().join("run.sh");
        fs::write(&path, b"#!/bin/sh\n").expect("write executable file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make file executable");

        let metadata = fs::symlink_metadata(path).expect("read executable file metadata");
        assert_eq!(
            untracked_tree_item_mode(&metadata),
            TreeItemMode::BlobExecutable
        );
    }

    #[cfg(unix)]
    #[test]
    fn untracked_symlink_is_a_link() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("create temporary directory");
        let target = temp.path().join("target");
        let link = temp.path().join("link");
        fs::write(&target, b"target").expect("write symlink target");
        symlink(&target, &link).expect("create symlink");

        let metadata = fs::symlink_metadata(link).expect("read symlink metadata");
        assert_eq!(untracked_tree_item_mode(&metadata), TreeItemMode::Link);
    }

    #[test]
    fn untracked_manifest_is_deterministic() {
        let manifest = UntrackedManifest {
            schema_version: 1,
            files: BTreeMap::from([(
                "a".into(),
                ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            )]),
        };
        let bytes = serde_json::to_vec(&manifest).expect("manifest serializes");
        let again = serde_json::to_vec(&manifest).expect("manifest serializes twice");
        assert_eq!(bytes, again);
    }

    #[cfg(unix)]
    async fn in01_snapshot_fixture() -> (tempfile::TempDir, WorkspaceSnapshotter, ClientStorage) {
        let dir = tempfile::tempdir().expect("create IN-01 tempdir");
        let root = dir.path().canonicalize().expect("canonical IN-01 root");
        let worktree = root.join("repo");
        let storage_path = worktree.join(".libra");
        fs::create_dir_all(&storage_path).expect("create .libra");
        let db_path = storage_path.join(util::DATABASE);
        let conn = crate::internal::db::create_database(
            db_path.to_str().expect("UTF-8 IN-01 database path"),
        )
        .await
        .expect("create IN-01 database");
        conn.close().await.expect("close IN-01 database");
        let scope = PinnedRequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: worktree.clone(),
            worktree_root: worktree,
            gitdir: storage_path.clone(),
            storage: storage_path.clone(),
        };
        let seed = ObjectHash::from_type_and_data(ObjectType::Blob, b"in01-seed");
        let snapshotter =
            WorkspaceSnapshotter::new(scope, WorkspaceStatePointer::new("in01", seed, 0));
        let storage =
            ClientStorage::try_init_local(storage_path.join("objects")).expect("IN-01 storage");
        (dir, snapshotter, storage)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in01_dangling_hash() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter, _storage) = in01_snapshot_fixture().await;
        symlink("missing", snapshotter.scope.worktree_root.join("dangle"))
            .expect("create dangling symlink");
        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan dangling symlink without ELOOP");
        let expected = ObjectHash::from_type_and_data(ObjectType::Blob, b"missing");
        assert_eq!(
            scan.untracked.get("dangle"),
            Some(&expected),
            "dangling symlink must hash target text 'missing'"
        );
        println!("IN01_BODY_REACHED=internal::operation::snapshot::tests::in01_dangling_hash");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in01_self_hash() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter, _storage) = in01_snapshot_fixture().await;
        symlink("self", snapshotter.scope.worktree_root.join("self"))
            .expect("create self-loop symlink");
        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan self-loop symlink without ELOOP");
        let expected = ObjectHash::from_type_and_data(ObjectType::Blob, b"self");
        assert_eq!(
            scan.untracked.get("self"),
            Some(&expected),
            "self-loop symlink must hash target text 'self'"
        );
        println!("IN01_BODY_REACHED=internal::operation::snapshot::tests::in01_self_hash");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in01_changed_link_partial() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter, storage) = in01_snapshot_fixture().await;
        let link = snapshotter.scope.worktree_root.join("link");
        symlink("old", &link).expect("create initial symlink -> old");
        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan initial symlink");
        assert!(scan.untracked.contains_key("link"));

        fs::remove_file(&link).expect("remove initial symlink");
        symlink("new", &link).expect("replace symlink -> new");

        let deadline = Instant::now() + snapshotter.timeout;
        let (_persisted, complete) = snapshotter
            .persist_files(&storage, &scan.untracked, &BTreeSet::new(), deadline)
            .expect("persist_files after link replacement");
        assert!(
            !complete,
            "replacing symlink target between scan and persist_files must mark persistence partial"
        );
        println!(
            "IN01_BODY_REACHED=internal::operation::snapshot::tests::in01_changed_link_partial"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in01_changed_link_excluded() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter, storage) = in01_snapshot_fixture().await;
        let link = snapshotter.scope.worktree_root.join("link");
        symlink("old", &link).expect("create initial symlink -> old");
        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan initial symlink");
        assert!(scan.untracked.contains_key("link"));

        fs::remove_file(&link).expect("remove initial symlink");
        symlink("new", &link).expect("replace symlink -> new");

        let deadline = Instant::now() + snapshotter.timeout;
        let (persisted, _complete) = snapshotter
            .persist_files(&storage, &scan.untracked, &BTreeSet::new(), deadline)
            .expect("persist_files after link replacement");
        assert!(
            !persisted.contains_key("link"),
            "replaced symlink must be excluded from persisted files"
        );
        println!(
            "IN01_BODY_REACHED=internal::operation::snapshot::tests::in01_changed_link_excluded"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn defer_in01_read_stable_file_rejects_parent_symlink_escape() {
        use std::os::unix::fs::symlink;

        let (dir, snapshotter, _storage) = in01_snapshot_fixture().await;
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside directory");
        fs::write(outside.join("secret.txt"), b"outside secret").expect("write outside secret");
        symlink(&outside, snapshotter.scope.worktree_root.join("escape"))
            .expect("create parent symlink to outside");

        let root_dir = crate::utils::beneath::open_root(&snapshotter.scope.worktree_root)
            .expect("open pinned root");
        let deadline = Instant::now() + snapshotter.timeout;
        let err = snapshotter
            .read_stable_file(&root_dir, Path::new("escape/secret.txt"), deadline)
            .expect_err("parent symlink component must be rejected without following outside");
        assert!(
            matches!(err, ScanError::Io(_)),
            "expected no-follow I/O rejection for parent symlink, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn defer_in01_persist_files_rejects_parent_dir_swapped_for_symlink() {
        use std::os::unix::fs::symlink;

        let (dir, snapshotter, storage) = in01_snapshot_fixture().await;
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside directory");
        let payload = b"same-or-outside-content";
        fs::write(outside.join("file.txt"), payload).expect("write outside file");

        let sub = snapshotter.scope.worktree_root.join("sub");
        fs::create_dir_all(&sub).expect("create worktree sub dir");
        fs::write(sub.join("file.txt"), payload).expect("write initial worktree file");

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan worktree before swap");
        assert!(scan.untracked.contains_key("sub/file.txt"));

        // Swap `sub` directory for a symlink pointing outside the worktree.
        fs::remove_dir_all(&sub).expect("remove real sub dir");
        symlink(&outside, &sub).expect("swap sub dir for outside symlink");

        let deadline = Instant::now() + snapshotter.timeout;
        let (persisted, modes, complete) = snapshotter
            .persist_files_with_modes(&storage, &scan.untracked, &BTreeSet::new(), deadline)
            .expect("persist_files_with_modes must not crash on raced parent swap");
        assert!(
            !complete,
            "swapping parent dir for symlink between scan and persist must mark snapshot partial"
        );
        assert!(
            !persisted.contains_key("sub/file.txt"),
            "file behind swapped parent symlink must not be persisted"
        );
        assert!(!modes.contains_key("sub/file.txt"));
        let oid = ObjectHash::from_type_and_data(ObjectType::Blob, payload);
        assert!(
            !storage.exist(&oid),
            "outside file content must never be written into object storage"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn defer_in01_tree_from_working_copy_binds_observed_mode_across_replacement() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        use git_internal::internal::object::ObjectTrait as _;

        let (_dir, snapshotter, storage) = in01_snapshot_fixture().await;
        let exec_path = snapshotter.scope.worktree_root.join("run.sh");
        fs::write(&exec_path, b"#!/bin/sh\necho hi\n").expect("write script");
        let mut perms = fs::metadata(&exec_path).expect("stat script").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&exec_path, perms).expect("chmod +x");

        let link_path = snapshotter.scope.worktree_root.join("alias");
        symlink("run.sh", &link_path).expect("create symlink");

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan initial files");
        let deadline = Instant::now() + snapshotter.timeout;
        let (untracked, untracked_modes, complete) = snapshotter
            .persist_files_with_modes(&storage, &scan.untracked, &BTreeSet::new(), deadline)
            .expect("persist_files_with_modes");
        assert!(complete);
        assert_eq!(
            untracked_modes.get("run.sh"),
            Some(&TreeItemMode::BlobExecutable)
        );
        assert_eq!(untracked_modes.get("alias"), Some(&TreeItemMode::Link));

        // Mutate entry types on disk AFTER persist and BEFORE tree construction:
        // `tree_from_working_copy` must preserve the observed mode bound to each OID.
        fs::remove_file(&exec_path).expect("remove script");
        symlink("mutated", &exec_path).expect("replace script with symlink");
        fs::remove_file(&link_path).expect("remove symlink");
        fs::write(&link_path, b"now a plain file").expect("replace symlink with plain file");

        let tree_oid = tree_from_working_copy(
            &storage,
            &Index::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
            &untracked,
            &untracked_modes,
            &snapshotter.scope.worktree_root,
        )
        .expect("build working copy tree");
        let raw_tree = storage.get(&tree_oid).expect("read working copy tree");
        let tree = git_internal::internal::object::tree::Tree::from_bytes(&raw_tree, tree_oid)
            .expect("decode working copy tree");
        let run_item = tree
            .tree_items
            .iter()
            .find(|item| item.name == "run.sh")
            .expect("run.sh tree item");
        assert_eq!(
            run_item.mode,
            TreeItemMode::BlobExecutable,
            "observed executable mode must stay bound to persisted blob OID"
        );
        let alias_item = tree
            .tree_items
            .iter()
            .find(|item| item.name == "alias")
            .expect("alias tree item");
        assert_eq!(
            alias_item.mode,
            TreeItemMode::Link,
            "observed symlink mode must stay bound to persisted link OID"
        );
    }

    #[cfg(unix)]
    async fn gii21_snapshot_fixture(
        tracked_files: &[(&str, &[u8])],
    ) -> (tempfile::TempDir, WorkspaceSnapshotter) {
        let dir = tempfile::tempdir().expect("create GII-21 tempdir");
        let root = dir.path().canonicalize().expect("canonical GII-21 root");
        let worktree = root.join("repo");
        let storage_path = worktree.join(".libra");
        fs::create_dir_all(storage_path.join("objects")).expect("create .libra/objects");

        #[cfg(feature = "storage-sqlite")]
        {
            let db_path = storage_path.join(util::DATABASE);
            let conn = crate::internal::db::create_database(
                db_path.to_str().expect("UTF-8 GII-21 database path"),
            )
            .await
            .expect("create GII-21 sqlite database");
            conn.close().await.expect("close GII-21 sqlite database");
        }
        #[cfg(not(feature = "storage-sqlite"))]
        {
            crate::storage::runtime::init_redb_repository_storage(&storage_path)
                .await
                .expect("init GII-21 redb repository storage");
        }

        let mut index = Index::new();
        for (rel, content) in tracked_files {
            let full = worktree.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create parent dirs");
            }
            fs::write(&full, content).expect("write tracked file");
            let oid = ObjectHash::from_type_and_data(ObjectType::Blob, content);
            let entry =
                IndexEntry::new_from_file(Path::new(rel), oid, &worktree).expect("index entry");
            index.add(entry);
        }
        index
            .save(storage_path.join("index"))
            .expect("save GII-21 index");

        let scope = PinnedRequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: worktree.clone(),
            worktree_root: worktree,
            gitdir: storage_path.clone(),
            storage: storage_path,
        };
        let seed = ObjectHash::from_type_and_data(ObjectType::Blob, b"gii21-seed");
        let snapshotter =
            WorkspaceSnapshotter::new(scope, WorkspaceStatePointer::new("gii21", seed, 0))
                .with_stat_short_circuit(false);
        assert_eq!(
            snapshotter.capture_policy,
            CapturePolicy::TrackedAndUntracked
        );
        (dir, snapshotter)
    }

    /// GII-21 AC7 / GIC-18 AC3: replacing a tracked directory with a dangling
    /// symlink completes with `Completeness::Full` and the exact expected `ScanResult`.
    #[cfg(unix)]
    #[tokio::test]
    async fn scan_completes_full_on_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter) = gii21_snapshot_fixture(&[("a/b/c/d", b"d\n")]).await;
        fs::remove_dir_all(snapshotter.scope.worktree_root.join("a/b")).expect("rm -rf a/b");
        symlink("missing", snapshotter.scope.worktree_root.join("a/b"))
            .expect("create dangling symlink a/b -> missing");

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan_working_copy must succeed on dangling symlink");
        let expected = ScanResult {
            tracked: BTreeMap::new(),
            untracked: BTreeMap::from([(
                "a/b".to_string(),
                ObjectHash::from_type_and_data(ObjectType::Blob, b"missing"),
            )]),
            completeness: Completeness::Full,
            bytes: 7,
            reused_index_oid: BTreeSet::new(),
        };
        assert_eq!(scan, expected);
    }

    /// GII-21 AC8 / GIC-18 AC3: replacing tracked directories with mutually-referential
    /// symlinks (`a/b -> b-2`, `a/b-2 -> b`) completes with `Completeness::Full` and
    /// the exact expected `ScanResult` (zero ELOOP errors).
    #[cfg(unix)]
    #[tokio::test]
    async fn scan_completes_full_on_leading_symlink_loop() {
        use std::os::unix::fs::symlink;

        let (_dir, snapshotter) =
            gii21_snapshot_fixture(&[("a/b/c/d", b"d\n"), ("a/b-2/c/d", b"d\n"), ("a/x", b"x\n")])
                .await;
        fs::remove_dir_all(snapshotter.scope.worktree_root.join("a/b")).expect("rm -rf a/b");
        symlink("b-2", snapshotter.scope.worktree_root.join("a/b"))
            .expect("create symlink a/b -> b-2");
        fs::remove_dir_all(snapshotter.scope.worktree_root.join("a/b-2")).expect("rm -rf a/b-2");
        symlink("b", snapshotter.scope.worktree_root.join("a/b-2"))
            .expect("create symlink a/b-2 -> b");

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan_working_copy must succeed on leading symlink loop");
        let expected = ScanResult {
            tracked: BTreeMap::from([(
                "a/x".to_string(),
                ObjectHash::from_type_and_data(ObjectType::Blob, b"x\n"),
            )]),
            untracked: BTreeMap::from([
                (
                    "a/b".to_string(),
                    ObjectHash::from_type_and_data(ObjectType::Blob, b"b-2"),
                ),
                (
                    "a/b-2".to_string(),
                    ObjectHash::from_type_and_data(ObjectType::Blob, b"b"),
                ),
            ]),
            completeness: Completeness::Full,
            bytes: 6,
            reused_index_oid: BTreeSet::new(),
        };
        assert_eq!(scan, expected);
    }

    async fn index_safety_snapshot_fixture()
    -> (tempfile::TempDir, WorkspaceSnapshotter, ClientStorage) {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};

        let dir = tempfile::tempdir().expect("create index-safety tempdir");
        let root = dir.path().canonicalize().expect("canonical root");
        let worktree = root.join("repo");
        let storage_path = worktree.join(".libra");
        fs::create_dir_all(storage_path.join("objects")).expect("create .libra/objects");

        let db_path = storage_path.join(util::DATABASE);
        let conn =
            crate::internal::db::create_database(db_path.to_str().expect("UTF-8 database path"))
                .await
                .expect("create repository database");
        crate::internal::model::reference::ActiveModel {
            name: Set(Some("main".to_string())),
            kind: Set(crate::internal::model::reference::ConfigKind::Head),
            commit: Set(None),
            remote: Set(None),
            worktree_id: Set(None),
            ..Default::default()
        }
        .insert(&conn)
        .await
        .expect("insert unborn HEAD");
        conn.close().await.expect("close setup database");

        let scope = PinnedRequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: worktree.clone(),
            worktree_root: worktree,
            gitdir: storage_path.clone(),
            storage: storage_path.clone(),
        };
        let storage = ClientStorage::try_init_local(storage_path.join("objects")).expect("storage");
        let seed = ObjectHash::from_type_and_data(ObjectType::Blob, b"index-safety-seed");
        let snapshotter =
            WorkspaceSnapshotter::new(scope, WorkspaceStatePointer::new("index-safety", seed, 0))
                .with_storage(storage.clone());
        (dir, snapshotter, storage)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_and_index_facet_reject_symlink_index_without_storing_secret() {
        use std::os::unix::fs::symlink;

        use super::super::{RawIndexFacet, StateFacet};

        let (_dir, mut snapshotter, storage) = index_safety_snapshot_fixture().await;
        let outside = tempfile::tempdir().expect("outside tempdir");
        let secret_path = outside.path().join("secret.txt");
        let secret_bytes = b"EXTERNAL_SECRET_FILE_MUST_NEVER_BE_CAPTURED\n";
        fs::write(&secret_path, secret_bytes).expect("write external secret");
        let secret_oid = ObjectHash::from_type_and_data(ObjectType::Blob, secret_bytes);

        let index_path = snapshotter.scope.gitdir.join("index");
        symlink(&secret_path, &index_path).expect("symlink .libra/index -> secret");

        let cap_err = snapshotter
            .capture()
            .await
            .expect_err("snapshot capture must reject symlink .libra/index");
        assert!(
            matches!(cap_err, SnapshotError::Index(ref msg) if msg.contains("symbolic-link")),
            "expected SnapshotError::Index mentioning symbolic-link, got: {cap_err:?}"
        );

        let scan_err = snapshotter
            .scan_working_copy()
            .await
            .expect_err("working-copy scan must reject symlink .libra/index");
        assert!(
            matches!(scan_err, ScanError::Index(ref msg) if msg.contains("symbolic-link")),
            "expected ScanError::Index mentioning symbolic-link, got: {scan_err:?}"
        );

        let facet = RawIndexFacet::new(snapshotter.scope.clone(), storage.clone());
        let facet_err = facet
            .capture(&FacetCaptureCtx::default())
            .expect_err("index facet capture must reject symlink .libra/index");
        assert!(
            matches!(facet_err, FacetError::Capture(ref msg) if msg.contains("symbolic-link")),
            "expected FacetError::Capture mentioning symbolic-link, got: {facet_err:?}"
        );

        assert!(
            !storage.exist(&secret_oid),
            "symlink target secret must never be stored as an object blob"
        );

        // Dangling symlink must also fail closed across capture, scan, and facet.
        fs::remove_file(&index_path).expect("remove live symlink");
        symlink(outside.path().join("missing-index"), &index_path)
            .expect("dangling symlink .libra/index");

        let dangling_cap_err = snapshotter
            .capture()
            .await
            .expect_err("snapshot capture must reject dangling symlink .libra/index");
        assert!(
            matches!(dangling_cap_err, SnapshotError::Index(ref msg) if msg.contains("symbolic-link")),
            "expected SnapshotError::Index on dangling symlink, got: {dangling_cap_err:?}"
        );
        let dangling_facet_err = facet
            .capture(&FacetCaptureCtx::default())
            .expect_err("index facet capture must reject dangling symlink .libra/index");
        assert!(
            matches!(dangling_facet_err, FacetError::Capture(ref msg) if msg.contains("symbolic-link")),
            "expected FacetError::Capture on dangling symlink, got: {dangling_facet_err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn snapshot_and_index_facet_reject_fifo_index_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        use super::super::{RawIndexFacet, StateFacet};

        let (_dir, mut snapshotter, storage) = index_safety_snapshot_fixture().await;
        let index_path = snapshotter.scope.gitdir.join("index");
        let c_index = CString::new(index_path.as_os_str().as_bytes()).expect("valid CString");
        // SAFETY: `c_index` is a valid NUL-terminated path for creating a test FIFO.
        let rc = unsafe { libc::mkfifo(c_index.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", io::Error::last_os_error());

        let cap_err = tokio::time::timeout(Duration::from_secs(5), snapshotter.capture())
            .await
            .expect("snapshot capture must not block on FIFO .libra/index")
            .expect_err("snapshot capture must reject FIFO .libra/index");
        assert!(
            matches!(cap_err, SnapshotError::Index(ref msg) if msg.contains("not a regular file")),
            "expected SnapshotError::Index mentioning not a regular file, got: {cap_err:?}"
        );

        let scan_err =
            tokio::time::timeout(Duration::from_secs(5), snapshotter.scan_working_copy())
                .await
                .expect("working-copy scan must not block on FIFO .libra/index")
                .expect_err("working-copy scan must reject FIFO .libra/index");
        assert!(
            matches!(scan_err, ScanError::Index(ref msg) if msg.contains("not a regular file")),
            "expected ScanError::Index mentioning not a regular file, got: {scan_err:?}"
        );

        let facet = RawIndexFacet::new(snapshotter.scope.clone(), storage);
        let facet_err = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || facet.capture(&FacetCaptureCtx::default())),
        )
        .await
        .expect("index facet capture must not block on FIFO .libra/index")
        .expect("join blocking facet capture")
        .expect_err("index facet capture must reject FIFO .libra/index");
        assert!(
            matches!(facet_err, FacetError::Capture(ref msg) if msg.contains("not a regular file")),
            "expected FacetError::Capture mentioning not a regular file, got: {facet_err:?}"
        );
    }

    #[tokio::test]
    async fn snapshot_and_index_facet_reject_oversized_regular_index() {
        use super::super::{RawIndexFacet, StateFacet};

        let (_dir, snapshotter, storage) = index_safety_snapshot_fixture().await;
        let mut snapshotter = snapshotter.with_limits(Duration::from_secs(10), 1000, 64);

        let oversized_bytes = vec![b'X'; 128];
        let oversized_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &oversized_bytes);
        fs::write(snapshotter.scope.gitdir.join("index"), &oversized_bytes)
            .expect("write oversized index");

        let cap_err = snapshotter
            .capture()
            .await
            .expect_err("snapshot capture must reject oversized .libra/index");
        assert!(
            matches!(cap_err, SnapshotError::Index(ref msg) if msg.contains("byte limit")),
            "expected SnapshotError::Index mentioning byte limit, got: {cap_err:?}"
        );

        let scan_err = snapshotter
            .scan_working_copy()
            .await
            .expect_err("working-copy scan must reject oversized .libra/index");
        assert!(
            matches!(scan_err, ScanError::Budget(ref msg) if msg.contains("byte limit")),
            "expected ScanError::Budget mentioning byte limit, got: {scan_err:?}"
        );

        let facet =
            RawIndexFacet::new(snapshotter.scope.clone(), storage.clone()).with_max_bytes(64);
        let facet_err = facet
            .capture(&FacetCaptureCtx::default())
            .expect_err("index facet capture must reject oversized .libra/index");
        assert!(
            matches!(facet_err, FacetError::Capture(ref msg) if msg.contains("byte limit")),
            "expected FacetError::Capture mentioning byte limit, got: {facet_err:?}"
        );

        assert!(
            !storage.exist(&oversized_oid),
            "oversized index payload must not be stored as a blob"
        );
    }

    #[tokio::test]
    async fn snapshot_and_index_facet_capture_normal_and_missing_index_cleanly() {
        use super::super::{RawIndexFacet, StateFacet};

        // 1. Missing `.libra/index` (unborn repo) captures cleanly.
        {
            let (_dir, mut snapshotter, storage) = index_safety_snapshot_fixture().await;
            let index_path = snapshotter.scope.gitdir.join("index");
            assert!(!index_path.exists());
            fs::write(snapshotter.scope.worktree_root.join("note.txt"), b"hello\n")
                .expect("write untracked file");

            let outcome = snapshotter
                .capture()
                .await
                .expect("capture with missing index must succeed");
            assert_eq!(outcome.snapshot.completeness, Completeness::Full);
            assert_eq!(
                storage
                    .get(&outcome.snapshot.raw_index_blob_oid)
                    .expect("empty raw index blob"),
                Vec::<u8>::new()
            );
            assert!(
                !index_path.exists(),
                "capture must not fabricate .libra/index"
            );

            let facet = RawIndexFacet::new(snapshotter.scope.clone(), storage.clone());
            let facet_cap = facet
                .capture(&FacetCaptureCtx::default())
                .expect("index facet capture with missing index");
            assert_eq!(facet_cap.meta["present"], false);
            assert_eq!(facet_cap.meta["length"], 0);
        }

        // 2. Normal regular `.libra/index` captures cleanly and preserves exact bytes.
        {
            let (_dir, mut snapshotter, storage) = index_safety_snapshot_fixture().await;
            let worktree = snapshotter.scope.worktree_root.clone();
            let tracked_bytes = b"tracked payload\n";
            fs::write(worktree.join("tracked.txt"), tracked_bytes).expect("write tracked file");
            let tracked_oid = ObjectHash::from_type_and_data(ObjectType::Blob, tracked_bytes);
            let mut index = Index::new();
            index.add(
                IndexEntry::new_from_file(Path::new("tracked.txt"), tracked_oid, &worktree)
                    .expect("index entry"),
            );
            let index_path = snapshotter.scope.gitdir.join("index");
            index.save(&index_path).expect("save regular index");
            let raw_bytes = fs::read(&index_path).expect("read saved index");

            let outcome = snapshotter
                .capture()
                .await
                .expect("capture with normal regular index must succeed");
            assert_eq!(outcome.snapshot.completeness, Completeness::Full);
            assert_eq!(
                storage
                    .get(&outcome.snapshot.raw_index_blob_oid)
                    .expect("raw index blob"),
                raw_bytes
            );
            assert!(storage.exist(&tracked_oid));

            let facet = RawIndexFacet::new(snapshotter.scope.clone(), storage.clone());
            let facet_cap = facet
                .capture(&FacetCaptureCtx::default())
                .expect("index facet capture with normal regular index");
            assert_eq!(facet_cap.meta["present"], true);
            assert_eq!(facet_cap.meta["length"], raw_bytes.len());
            assert_eq!(
                storage
                    .get(&facet_cap.payload_oid.expect("payload oid"))
                    .expect("facet blob"),
                raw_bytes
            );
        }
    }

    fn build_single_entry_index_bytes(worktree: &Path, filename: &str, content: &[u8]) -> Vec<u8> {
        let oid = ObjectHash::from_type_and_data(ObjectType::Blob, content);
        let mut index = Index::new();
        index.add(
            IndexEntry::new_from_file(Path::new(filename), oid, worktree).expect("index entry"),
        );
        let tmp = tempfile::NamedTempFile::new().expect("temp index file");
        index.save(tmp.path()).expect("save temp index");
        fs::read(tmp.path()).expect("read temp index bytes")
    }

    #[tokio::test]
    async fn capture_and_scan_reuse_single_preloaded_index_image() {
        let (_dir, snapshotter, storage) = index_safety_snapshot_fixture().await;
        let worktree = snapshotter.scope.worktree_root.clone();
        let index_path = snapshotter.scope.gitdir.join("index");

        fs::write(worktree.join("a.txt"), b"alpha\n").expect("write a.txt");
        fs::write(worktree.join("b.txt"), b"bravo\n").expect("write b.txt");
        let index_a_bytes = build_single_entry_index_bytes(&worktree, "a.txt", b"alpha\n");
        let index_b_bytes = build_single_entry_index_bytes(&worktree, "b.txt", b"bravo\n");
        assert_ne!(index_a_bytes, index_b_bytes);

        // Direct check: scan_working_copy_until_with_index uses the preloaded
        // index image instead of re-opening `.libra/index` from disk.
        fs::write(&index_path, &index_a_bytes).expect("write index A");
        let opened_a = read_index_nofollow_bounded(&index_path, snapshotter.max_bytes)
            .expect("preload index A");
        fs::write(&index_path, &index_b_bytes).expect("overwrite on-disk index with B");

        let deadline = Instant::now() + snapshotter.timeout;
        let scan_with_a = snapshotter
            .scan_working_copy_until_with_index(deadline, Some(opened_a.as_ref()))
            .await
            .expect("scan with preloaded index A");
        assert!(scan_with_a.tracked.contains_key("a.txt"));
        assert!(!scan_with_a.tracked.contains_key("b.txt"));
        assert!(scan_with_a.untracked.contains_key("b.txt"));
        assert!(!scan_with_a.untracked.contains_key("a.txt"));

        // Preloaded absent index (`Some(None)`) must also ignore a newly created
        // on-disk `.libra/index`.
        let scan_with_absent = snapshotter
            .scan_working_copy_until_with_index(deadline, Some(None))
            .await
            .expect("scan with preloaded absent index");
        assert!(scan_with_absent.tracked.is_empty());
        assert!(scan_with_absent.untracked.contains_key("a.txt"));
        assert!(scan_with_absent.untracked.contains_key("b.txt"));

        // End-to-end capture check: mutating `.libra/index` after preload must
        // keep scan, raw_index_blob_oid, and index_tree_oid bound to image A
        // while downgrading completeness to Partial.
        fs::write(&index_path, &index_a_bytes).expect("restore index A");
        let hook_index_path = index_path.clone();
        let hook_index_b = index_b_bytes.clone();
        let mut snapshotter = snapshotter.with_after_index_preload_hook(move || {
            fs::write(&hook_index_path, &hook_index_b).expect("mutate index to B after preload");
        });

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture after mid-scan index change");
        let expected_raw_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &index_a_bytes);
        assert_eq!(outcome.snapshot.raw_index_blob_oid, expected_raw_oid);
        assert_eq!(
            storage
                .get(&outcome.snapshot.raw_index_blob_oid)
                .expect("stored raw index blob"),
            index_a_bytes
        );
        let untracked_manifest: UntrackedManifest = serde_json::from_slice(
            &storage
                .get(&outcome.snapshot.untracked_manifest_oid)
                .expect("stored untracked manifest"),
        )
        .expect("decode untracked manifest");
        assert!(
            untracked_manifest.files.contains_key("b.txt"),
            "scan must have observed image A where b.txt is untracked"
        );
        assert!(
            !untracked_manifest.files.contains_key("a.txt"),
            "scan must have observed image A where a.txt is tracked"
        );
        assert_eq!(
            outcome.snapshot.completeness,
            Completeness::Partial,
            "index drift between preload and post-scan check must downgrade completeness"
        );
    }

    #[tokio::test]
    async fn same_length_same_mtime_index_rewrite_marks_snapshot_partial() {
        use std::io::Write as _;

        // 1. Unit check on fingerprint consistency helper: identical metadata
        // (present, len, modified, Unix dev/ino) with different SHA-256 fails.
        let fixed_time = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let fp_a = IndexFingerprint {
            present: true,
            len: 128,
            modified: fixed_time,
            #[cfg(unix)]
            dev_ino: Some((7, 42)),
            content_sha256: sha256_bytes(b"index-image-aaaa"),
        };
        let fp_b = IndexFingerprint {
            present: true,
            len: 128,
            modified: fixed_time,
            #[cfg(unix)]
            dev_ino: Some((7, 42)),
            content_sha256: sha256_bytes(b"index-image-bbbb"),
        };
        assert!(index_snapshots_consistent(&fp_a, false, &fp_a, false));
        assert!(
            !index_snapshots_consistent(&fp_a, false, &fp_b, false),
            "same-length, same-mtime, same-inode content rewrite must fail consistency check"
        );
        assert!(!index_snapshots_consistent(&fp_a, true, &fp_a, false));
        assert!(!index_snapshots_consistent(&fp_a, false, &fp_a, true));

        let fp_absent = index_fingerprint(None);
        let fp_present_empty = IndexFingerprint {
            present: true,
            len: 0,
            modified: None,
            #[cfg(unix)]
            dev_ino: None,
            content_sha256: sha256_bytes(&[]),
        };
        assert!(
            !index_snapshots_consistent(&fp_absent, false, &fp_present_empty, false),
            "absent vs present empty index must fail consistency check"
        );

        // 2. End-to-end capture check with an in-place same-length, same-mtime
        // rewrite of `.libra/index` during the scan window.
        let (_dir, snapshotter, _storage) = index_safety_snapshot_fixture().await;
        let worktree = snapshotter.scope.worktree_root.clone();
        let index_path = snapshotter.scope.gitdir.join("index");

        fs::write(worktree.join("a.txt"), b"alpha\n").expect("write a.txt");
        fs::write(worktree.join("b.txt"), b"bravo\n").expect("write b.txt");
        let index_a_bytes = build_single_entry_index_bytes(&worktree, "a.txt", b"alpha\n");
        let index_b_bytes = build_single_entry_index_bytes(&worktree, "b.txt", b"bravo\n");
        assert_eq!(
            index_a_bytes.len(),
            index_b_bytes.len(),
            "single-entry indexes with equal path lengths must have equal byte lengths"
        );
        assert_ne!(index_a_bytes, index_b_bytes);

        fs::write(&index_path, &index_a_bytes).expect("write initial index A");
        let before = read_index_nofollow_bounded(&index_path, snapshotter.max_bytes)
            .expect("read before index")
            .expect("initial index must exist");
        let original_mtime = before.modified.expect("index mtime");

        let hook_index_path = index_path.clone();
        let hook_index_b = index_b_bytes.clone();
        let mut snapshotter = snapshotter.with_after_index_preload_hook(move || {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .open(&hook_index_path)
                .expect("open index in place");
            file.write_all(&hook_index_b)
                .expect("overwrite index bytes in place");
            file.flush().expect("flush overwritten index");
            file.set_modified(original_mtime)
                .expect("restore original index mtime");
        });

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture after same-length same-mtime rewrite");

        let after = read_index_nofollow_bounded(&index_path, snapshotter.max_bytes)
            .expect("read after index")
            .expect("rewritten index must exist");
        assert_eq!(before.len, after.len, "length must remain identical");
        assert_eq!(
            before.modified, after.modified,
            "mtime must remain identical"
        );
        #[cfg(unix)]
        assert_eq!(
            (before.dev, before.ino),
            (after.dev, after.ino),
            "in-place rewrite must preserve dev/ino"
        );
        assert_ne!(
            before.content_sha256, after.content_sha256,
            "content SHA-256 must detect the rewrite"
        );
        assert_eq!(
            outcome.snapshot.raw_index_blob_oid,
            ObjectHash::from_type_and_data(ObjectType::Blob, &index_a_bytes)
        );
        assert_eq!(
            outcome.snapshot.completeness,
            Completeness::Partial,
            "same-length same-mtime rewrite must downgrade snapshot completeness to Partial"
        );
    }

    #[tokio::test]
    async fn index_facet_disagreement_marks_snapshot_partial() {
        let empty_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &[]);
        let other_oid = ObjectHash::from_type_and_data(ObjectType::Blob, b"different-index");

        let make_capture =
            |present: bool, payload_oid: Option<ObjectHash>| super::super::FacetCapture {
                facet: super::super::FacetName::from("index"),
                schema_version: 1,
                payload_oid,
                meta: serde_json::json!({"byte_exact": true, "length": 0, "present": present}),
            };

        assert!(index_facet_matches_captured_index(
            Some(&make_capture(true, Some(other_oid))),
            true,
            other_oid
        ));
        assert!(!index_facet_matches_captured_index(
            Some(&make_capture(true, Some(empty_oid))),
            true,
            other_oid
        ));
        assert!(!index_facet_matches_captured_index(
            Some(&make_capture(false, Some(empty_oid))),
            true,
            empty_oid
        ));
        assert!(index_facet_matches_captured_index(
            Some(&make_capture(false, Some(empty_oid))),
            false,
            empty_oid
        ));
        assert!(!index_facet_matches_captured_index(
            Some(&make_capture(true, Some(empty_oid))),
            false,
            empty_oid
        ));
        assert!(!index_facet_matches_captured_index(None, false, empty_oid));

        // End-to-end: `.libra/index` absent at before/after scan, then created
        // as an empty file right before the `"index"` facet captures it.
        let (_dir, snapshotter, _storage) = index_safety_snapshot_fixture().await;
        let index_path = snapshotter.scope.gitdir.join("index");
        assert!(!index_path.exists());
        let hook_index_path = index_path.clone();
        let mut snapshotter = snapshotter.with_before_facet_capture_hook(move || {
            fs::write(&hook_index_path, b"").expect("create empty index before facet capture");
        });

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture with index created before facet capture");
        assert_eq!(
            outcome.snapshot.completeness,
            Completeness::Partial,
            "absent-to-present drift before index facet capture must mark snapshot Partial"
        );

        // End-to-end: present `.libra/index` unchanged across before/after scan,
        // then rewritten right before the `"index"` facet captures it.
        let (_dir2, snapshotter2, _storage2) = index_safety_snapshot_fixture().await;
        let worktree2 = snapshotter2.scope.worktree_root.clone();
        let index_path2 = snapshotter2.scope.gitdir.join("index");
        fs::write(worktree2.join("a.txt"), b"alpha\n").expect("write a.txt");
        fs::write(worktree2.join("b.txt"), b"bravo\n").expect("write b.txt");
        let index_a_bytes = build_single_entry_index_bytes(&worktree2, "a.txt", b"alpha\n");
        let index_b_bytes = build_single_entry_index_bytes(&worktree2, "b.txt", b"bravo\n");
        fs::write(&index_path2, &index_a_bytes).expect("write initial index A");
        let hook_path2 = index_path2.clone();
        let hook_bytes2 = index_b_bytes.clone();
        let mut snapshotter2 = snapshotter2.with_before_facet_capture_hook(move || {
            fs::write(&hook_path2, &hook_bytes2).expect("rewrite index before facet capture");
        });

        let outcome2 = snapshotter2
            .capture()
            .await
            .expect("capture with index rewritten before facet capture");
        assert_eq!(
            outcome2.snapshot.raw_index_blob_oid,
            ObjectHash::from_type_and_data(ObjectType::Blob, &index_a_bytes)
        );
        assert_eq!(
            outcome2.snapshot.completeness,
            Completeness::Partial,
            "present-to-modified drift before index facet capture must mark snapshot Partial"
        );
    }

    #[cfg(any(unix, windows))]
    async fn defer_in03_snapshot_fixture(
        tracked_files: &[(&str, &[u8])],
    ) -> (tempfile::TempDir, WorkspaceSnapshotter, ClientStorage) {
        let dir = tempfile::tempdir().expect("create DEFER-IN-03 tempdir");
        let root = dir
            .path()
            .canonicalize()
            .expect("canonical DEFER-IN-03 root");
        let worktree = root.join("repo");
        let storage_path = worktree.join(".libra");
        fs::create_dir_all(storage_path.join("objects")).expect("create .libra/objects");

        #[cfg(feature = "storage-sqlite")]
        {
            use sea_orm::{ActiveModelTrait, ActiveValue::Set};

            let db_path = storage_path.join(util::DATABASE);
            let conn = crate::internal::db::create_database(
                db_path.to_str().expect("UTF-8 DEFER-IN-03 database path"),
            )
            .await
            .expect("create DEFER-IN-03 sqlite database");
            crate::internal::model::reference::ActiveModel {
                name: Set(Some("main".to_string())),
                kind: Set(crate::internal::model::reference::ConfigKind::Head),
                commit: Set(None),
                remote: Set(None),
                worktree_id: Set(None),
                ..Default::default()
            }
            .insert(&conn)
            .await
            .expect("seed DEFER-IN-03 sqlite HEAD");
            conn.close()
                .await
                .expect("close DEFER-IN-03 sqlite database");
        }
        #[cfg(not(feature = "storage-sqlite"))]
        {
            crate::storage::runtime::init_redb_repository_storage(&storage_path)
                .await
                .expect("init DEFER-IN-03 redb repository storage");
            let git_store = crate::storage::runtime::open_git_store_read_write(&storage_path)
                .await
                .expect("open DEFER-IN-03 redb git store");
            crate::internal::head::Head::update_for_scope_result_with_store(
                &*git_store,
                crate::internal::head::Head::Branch("main".to_string()),
                None,
                &crate::internal::worktree_scope::WorktreeScope::Main,
            )
            .await
            .expect("seed DEFER-IN-03 redb HEAD");
        }

        let mut index = Index::new();
        for (rel, content) in tracked_files {
            let full = worktree.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create tracked parent dirs");
            }
            fs::write(&full, content).expect("write tracked file");
            let oid = ObjectHash::from_type_and_data(ObjectType::Blob, content);
            let entry =
                IndexEntry::new_from_file(Path::new(rel), oid, &worktree).expect("index entry");
            index.add(entry);
        }
        index
            .save(storage_path.join("index"))
            .expect("save DEFER-IN-03 index");

        let storage = ClientStorage::try_init_local(storage_path.join("objects"))
            .expect("DEFER-IN-03 storage");
        let scope = PinnedRequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: worktree.clone(),
            worktree_root: worktree,
            gitdir: storage_path.clone(),
            storage: storage_path,
        };
        let seed = ObjectHash::from_type_and_data(ObjectType::Blob, b"defer-in03-seed");
        let snapshotter =
            WorkspaceSnapshotter::new(scope, WorkspaceStatePointer::new("defer-in03", seed, 0))
                .with_storage(storage.clone())
                .with_stat_short_circuit(false);
        (dir, snapshotter, storage)
    }

    #[cfg(unix)]
    fn create_dir_link_or_junction(link: &Path, target: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_dir_link_or_junction(link: &Path, target: &Path) -> io::Result<()> {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()?;
        if status.success() {
            return Ok(());
        }
        std::os::windows::fs::symlink_dir(target, link)
    }

    /// DEFER-IN-03: symlinks (Unix) and directory junctions / reparse points
    /// (Windows `mklink /J`) must never be followed into host targets or
    /// descended into during `scan_working_copy` or `capture`.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn defer_in03_directory_link_or_junction_never_descends_into_outside_target() {
        use git_internal::internal::object::ObjectTrait as _;

        let (_dir, mut snapshotter, storage) = defer_in03_snapshot_fixture(&[]).await;
        let outside = tempfile::tempdir().expect("create outside directory");
        let secret_bytes = b"DEFER_IN03_OUTSIDE_SECRET_DO_NOT_READ\n";
        let deep_bytes = b"DEFER_IN03_DEEP_SECRET_DO_NOT_READ\n";
        fs::create_dir_all(outside.path().join("nested")).expect("create outside/nested");
        fs::write(outside.path().join("secret.txt"), secret_bytes).expect("write outside secret");
        fs::write(outside.path().join("nested/deep.txt"), deep_bytes)
            .expect("write outside deep secret");
        let secret_oid = ObjectHash::from_type_and_data(ObjectType::Blob, secret_bytes);
        let deep_oid = ObjectHash::from_type_and_data(ObjectType::Blob, deep_bytes);

        let worktree = snapshotter.scope.worktree_root.clone();
        fs::write(worktree.join("plain.txt"), b"plain\n").expect("write plain.txt");
        create_dir_link_or_junction(&worktree.join("escape"), outside.path())
            .expect("create directory symlink or junction");

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan_working_copy must not fail on directory link/junction");
        assert_eq!(scan.completeness, Completeness::Full);
        assert!(scan.untracked.contains_key("plain.txt"));
        assert!(scan.untracked.contains_key("escape"));
        assert!(
            !scan.untracked.contains_key("escape/secret.txt")
                && !scan.untracked.contains_key("escape/nested/deep.txt"),
            "scanner must never descend into directory symlink or junction: {:?}",
            scan.untracked
        );

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture must succeed without descending into directory link/junction");
        assert_eq!(outcome.snapshot.completeness, Completeness::Full);
        assert!(!storage.exist(&secret_oid));
        assert!(!storage.exist(&deep_oid));

        let raw_tree = storage
            .get(&outcome.snapshot.working_copy_tree_oid)
            .expect("read working copy tree");
        let tree = git_internal::internal::object::tree::Tree::from_bytes(
            &raw_tree,
            outcome.snapshot.working_copy_tree_oid,
        )
        .expect("decode working copy tree");
        let escape_item = tree
            .tree_items
            .iter()
            .find(|item| item.name == "escape")
            .expect("escape tree item");
        assert_eq!(escape_item.mode, TreeItemMode::Link);
        let plain_item = tree
            .tree_items
            .iter()
            .find(|item| item.name == "plain.txt")
            .expect("plain.txt tree item");
        assert_eq!(plain_item.mode, TreeItemMode::Blob);
    }

    /// DEFER-IN-03: tracked descendants beneath a replaced directory symlink or
    /// Windows junction must be rejected without following into outside files.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn defer_in03_tracked_leading_reparse_or_symlink_is_rejected_without_escape() {
        let (_dir, mut snapshotter, storage) =
            defer_in03_snapshot_fixture(&[("sub/secret.txt", b"initial tracked\n")]).await;
        let outside = tempfile::tempdir().expect("create outside directory");
        let outside_secret = b"EXTERNAL_SECRET_MUST_NEVER_BE_CAPTURED\n";
        fs::write(outside.path().join("secret.txt"), outside_secret).expect("write outside secret");
        let outside_oid = ObjectHash::from_type_and_data(ObjectType::Blob, outside_secret);

        let sub = snapshotter.scope.worktree_root.join("sub");
        fs::remove_dir_all(&sub).expect("remove real sub directory");
        create_dir_link_or_junction(&sub, outside.path())
            .expect("replace sub dir with symlink or junction");

        assert!(
            path_has_symlink_leading_component(
                &snapshotter.scope.worktree_root,
                Path::new("sub/secret.txt")
            ),
            "leading directory link/junction must be detected before metadata inspection"
        );

        let root_dir = crate::utils::beneath::open_root(&snapshotter.scope.worktree_root)
            .expect("open pinned root");
        let deadline = Instant::now() + snapshotter.timeout;
        let lstat_err = lstat_with_reparse_beneath(&root_dir, Path::new("sub/secret.txt"))
            .err()
            .expect("lstat through symlink/junction parent must fail");
        assert!(
            is_raced_or_symlink_rejection(&lstat_err),
            "expected no-follow rejection on lstat, got: {lstat_err:?}"
        );
        let read_err = snapshotter
            .read_stable_file(&root_dir, Path::new("sub/secret.txt"), deadline)
            .expect_err("read_stable_file must reject symlink/junction parent");
        assert!(
            matches!(read_err, ScanError::Io(ref error) if is_raced_or_symlink_rejection(error)),
            "expected no-follow I/O rejection in read_stable_file, got: {read_err:?}"
        );

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan must succeed without following sub");
        assert!(!scan.tracked.contains_key("sub/secret.txt"));
        assert!(!scan.untracked.contains_key("sub/secret.txt"));
        assert!(scan.untracked.contains_key("sub"));

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture must succeed without capturing outside secret");
        assert_eq!(outcome.snapshot.completeness, Completeness::Full);
        assert!(
            !storage.exist(&outside_oid),
            "outside secret content behind symlink/junction must never enter object storage"
        );
    }

    /// DEFER-IN-03: dangling symlinks/junctions hash without following, and a
    /// symlink/reparse `.libra/index` fails closed.
    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn defer_in03_dangling_reparse_and_index_reparse_fail_safely() {
        let (_dir, mut snapshotter, _storage) = defer_in03_snapshot_fixture(&[]).await;
        let outside = tempfile::tempdir().expect("create outside dir");
        let worktree = snapshotter.scope.worktree_root.clone();
        fs::write(worktree.join("ok.txt"), b"ok\n").expect("write ok.txt");

        let dangling_target = outside.path().join("nonexistent-target");
        create_dir_link_or_junction(&worktree.join("dangling"), &dangling_target)
            .expect("create dangling symlink/junction");

        let root_dir =
            crate::utils::beneath::open_root(&worktree).expect("open pinned worktree root");
        let stat = lstat_with_reparse_beneath(&root_dir, Path::new("dangling"))
            .expect("dangling link/junction lstat must succeed without following");
        assert!(stat.is_reparse_point);

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan must handle dangling link/junction without error");
        assert_eq!(scan.completeness, Completeness::Full);
        assert!(scan.untracked.contains_key("ok.txt"));
        assert!(scan.untracked.contains_key("dangling"));

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture must handle dangling link/junction cleanly");
        assert_eq!(outcome.snapshot.completeness, Completeness::Full);

        let index_path = snapshotter.scope.gitdir.join("index");
        fs::remove_file(&index_path).expect("remove regular index");
        create_dir_link_or_junction(&index_path, outside.path())
            .expect("replace index with symlink/junction");
        let idx_err = read_index_nofollow_bounded(&index_path, snapshotter.max_bytes)
            .expect_err("reparse-point or symlink index must fail closed");
        assert_eq!(idx_err, IndexReadError::Symlink);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn defer_in03_windows_directory_symlink_and_junction_matrix() {
        let (_dir, mut snapshotter, storage) = defer_in03_snapshot_fixture(&[]).await;
        let outside = tempfile::tempdir().expect("create outside directory");
        let secret = b"WINDOWS_REPARSE_SECRET\n";
        fs::write(outside.path().join("secret.txt"), secret).expect("write outside secret");
        let secret_oid = ObjectHash::from_type_and_data(ObjectType::Blob, secret);

        let worktree = snapshotter.scope.worktree_root.clone();
        // 1. Explicit `cmd /C mklink /J` junction (always unprivileged on Windows).
        let junction = worktree.join("junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .status()
            .expect("run mklink /J");
        assert!(status.success(), "mklink /J must succeed");

        // 2. Directory symlink (`symlink_dir`) when Developer Mode / privilege permits.
        let dir_symlink = worktree.join("dir_sym");
        let mut tested_dir_symlink = false;
        match std::os::windows::fs::symlink_dir(outside.path(), &dir_symlink) {
            Ok(()) => tested_dir_symlink = true,
            Err(err) if err.raw_os_error() == Some(1314) => {}
            Err(err) => panic!("unexpected symlink_dir failure: {err:?}"),
        }

        // 3. Dangling directory symlink (when privilege permits) and dangling junction.
        let dangling_junc = worktree.join("dangling_junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&dangling_junc)
            .arg(outside.path().join("missing"))
            .status()
            .expect("run dangling mklink /J");
        assert!(status.success(), "dangling mklink /J must succeed");

        let root_dir = crate::utils::beneath::open_root(&worktree).expect("open root");
        let junc_stat =
            lstat_with_reparse_beneath(&root_dir, Path::new("junc")).expect("lstat junction");
        assert!(junc_stat.is_reparse_point);

        let scan = snapshotter
            .scan_working_copy()
            .await
            .expect("scan Windows reparse points");
        assert_eq!(scan.completeness, Completeness::Full);
        assert!(scan.untracked.contains_key("junc"));
        assert!(scan.untracked.contains_key("dangling_junc"));
        assert!(!scan.untracked.contains_key("junc/secret.txt"));
        assert!(!scan.untracked.contains_key("dir_sym/secret.txt"));
        if tested_dir_symlink {
            assert!(scan.untracked.contains_key("dir_sym"));
        }

        let outcome = snapshotter
            .capture()
            .await
            .expect("capture Windows reparse points");
        assert_eq!(outcome.snapshot.completeness, Completeness::Full);
        assert!(!storage.exist(&secret_oid));
    }

    #[cfg(windows)]
    #[test]
    fn lstat_dir_cache_matches_uncached_rejects_junction_and_releases_handles() {
        let dir = tempfile::tempdir().expect("create lstat cache tempdir");
        let root = dir
            .path()
            .canonicalize()
            .expect("canonicalize lstat cache root");
        let outside = tempfile::tempdir().expect("create junction target");

        fs::write(root.join("root.txt"), b"root").expect("write root.txt");
        fs::write(root.join("other.txt"), b"other").expect("write other.txt");
        fs::create_dir_all(root.join("sub").join("deep")).expect("create nested dirs");
        fs::write(root.join("sub").join("one.txt"), b"one").expect("write sub/one.txt");
        fs::write(root.join("sub").join("two.txt"), b"two").expect("write sub/two.txt");
        fs::write(root.join("sub").join("deep").join("three.txt"), b"three")
            .expect("write sub/deep/three.txt");
        create_dir_link_or_junction(&root.join("junction"), outside.path())
            .expect("create junction in root");

        let root_dir = crate::utils::beneath::open_root(&root).expect("open pinned root");
        let mut cache = LstatDirCache::new(&root_dir);

        for relative in [
            "root.txt",
            "other.txt",
            "./sub/one.txt",
            "sub/one.txt",
            "sub/two.txt",
            "sub/deep/three.txt",
        ] {
            let relative = Path::new(relative);
            let cached = cache
                .lstat(relative)
                .unwrap_or_else(|error| panic!("cached lstat failed for {relative:?}: {error}"));
            let uncached = lstat_with_reparse_beneath(&root_dir, relative)
                .unwrap_or_else(|error| panic!("uncached lstat failed for {relative:?}: {error}"));
            assert_eq!(
                cached.raw, uncached.raw,
                "metadata mismatch for {relative:?}"
            );
            assert_eq!(
                cached.is_reparse_point, uncached.is_reparse_point,
                "reparse flag mismatch for {relative:?}"
            );
            assert_eq!(
                cached.change_time, uncached.change_time,
                "change time mismatch for {relative:?}"
            );
        }
        assert_eq!(
            cache.parents.len(),
            2,
            "root files must not add parent entries and shared parents must be cached once"
        );

        let before_junction = cache.parents.len();
        let junction_err = cache
            .lstat(Path::new("junction/file.txt"))
            .err()
            .expect("lstat through a directory junction must fail closed");
        assert!(
            is_raced_or_symlink_rejection(&junction_err),
            "expected no-follow rejection through junction, got: {junction_err:?}"
        );
        assert_eq!(cache.parents.len(), before_junction);
        assert!(
            !cache.parents.contains_key(Path::new("junction")),
            "failed junction parent must not enter the cache"
        );

        {
            let mut bounded = LstatDirCache::with_capacity(&root_dir, 2);
            for index in 0..3usize {
                let dir_name = format!("bounded-{index}");
                let subdir = root.join(&dir_name);
                fs::create_dir(&subdir).expect("create bounded subdir");
                fs::write(subdir.join("file.txt"), b"bounded").expect("write bounded file");
                let relative = PathBuf::from(&dir_name).join("file.txt");
                bounded
                    .lstat(&relative)
                    .expect("bounded cache lstat must succeed");
                let expected_len = if index < 2 { index + 1 } else { 1 };
                assert_eq!(
                    bounded.parents.len(),
                    expected_len,
                    "cache must clear and keep parent handles bounded"
                );
            }
            assert!(bounded.parents.len() <= MAX_CACHED_PARENT_DIRS);
        }

        drop(cache);
        drop(root_dir);
        crate::utils::beneath::clear_cached_root();

        fs::rename(
            root.join("sub").join("deep"),
            root.join("sub").join("deep-renamed"),
        )
        .expect("nested cached directory handle must be released before rename");
        fs::rename(root.join("sub"), root.join("sub-renamed"))
            .expect("cached parent directory handle must be released before rename");
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn defer_in03_raced_or_symlink_rejection_and_stat_short_circuit_guard() {
        assert!(is_raced_or_symlink_rejection(&io::Error::new(
            io::ErrorKind::NotFound,
            "missing",
        )));
        assert!(is_raced_or_symlink_rejection(&io::Error::new(
            io::ErrorKind::NotADirectory,
            "not dir",
        )));

        let (_dir, snapshotter, storage) = defer_in03_snapshot_fixture(&[]).await;
        let _cwd_guard = ChangeDirGuard::new(&snapshotter.scope.worktree_root);
        let payload = b"reparse-guard-payload\n";
        let oid = ObjectHash::from_type_and_data(ObjectType::Blob, payload);
        storage
            .put(&oid, payload, ObjectType::Blob)
            .expect("store payload blob");

        let relative = Path::new("reparse.txt");
        let full_path = snapshotter.scope.worktree_root.join(relative);
        fs::write(&full_path, payload).expect("write regular file");
        let mut index = Index::new();
        let entry = IndexEntry::new_from_file(relative, oid, &snapshotter.scope.worktree_root)
            .expect("index entry");
        index.add(entry);

        let meta = fs::symlink_metadata(&full_path).expect("lstat regular file");
        let raw = crate::utils::beneath::RawLstat::from_metadata(&meta).expect("raw lstat");
        let ctx = ShortCircuitCtx {
            index: &index,
            index_file_mtime: Some(SystemTime::now() + Duration::from_secs(60)),
            autocrlf: false,
            worktree_root: &snapshotter.scope.worktree_root,
            storage: &storage,
        };

        // Control check: a clean regular file short-circuits to the stored OID.
        let clean_stat = NofollowStat {
            raw: raw.clone(),
            is_reparse_point: false,
            #[cfg(windows)]
            change_time: Some(UNIX_EPOCH),
        };
        assert_eq!(
            try_reuse_index_oid_with_stat(&ctx, "reparse.txt", relative, &clean_stat)
                .expect("clean stat check must not error"),
            Some(oid),
            "control regular file should hit the stat short-circuit"
        );

        // Simulate a non-symlink Windows reparse point (`is_file = true, is_symlink = false`,
        // `FILE_ATTRIBUTE_REPARSE_POINT` set): stat short-circuit must never reuse the index OID.
        let reparse_stat = NofollowStat {
            raw,
            is_reparse_point: true,
            #[cfg(windows)]
            change_time: Some(UNIX_EPOCH),
        };
        let reused = try_reuse_index_oid_with_stat(&ctx, "reparse.txt", relative, &reparse_stat)
            .expect("reparse stat guard must not error");
        assert_eq!(
            reused, None,
            "Windows reparse points must never hit the stat short-circuit"
        );
    }
}
