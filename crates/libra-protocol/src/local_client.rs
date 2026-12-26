//! Local protocol client using filesystem paths to run upload-pack/receive-pack locally and stream pack data over async pipes.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env, fs,
    future::Future,
    io::{BufReader, BufWriter, Error as IoError, Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use bytes::{Bytes, BytesMut};
use futures_util::stream;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::{
        object::{
            ObjectTrait,
            commit::Commit,
            tag::Tag,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::entry::Entry,
    },
};
use libra_core::{
    internal::{
        branch::Branch, config::ConfigKv, db::get_db_conn_instance_for_path, head::Head, reflog,
        shallow::ShallowSet, tag,
    },
    utils::{
        client_storage::ClientStorage,
        util::{DATABASE, cur_dir},
    },
};
use tokio::sync::Mutex;
use url::Url;

use super::{DiscoveryResult, FetchStream, ObjectFilter, ProtocolClient};
use crate::{DiscRef, git_protocol::ServiceType};

static PACK_OBJECTS_FILTER_TRACER: OnceLock<fn(&str)> = OnceLock::new();

/// Register the process-global `pack-objects --filter` trace hook from the root
/// CLI crate (`MEM16-04`). When no hook is registered (standalone library
/// callers), [`emit_pack_objects_filter_trace`] falls back to inspecting
/// `LIBRA_TRACE` / `GIT_TRACE` directly so trace lines are never silently lost.
#[doc(hidden)]
pub fn register_pack_objects_filter_tracer(tracer: fn(&str)) {
    let _ = PACK_OBJECTS_FILTER_TRACER.set(tracer);
}

fn emit_pack_objects_filter_trace(filter_spec: &str) {
    if let Some(tracer) = PACK_OBJECTS_FILTER_TRACER.get() {
        tracer(filter_spec);
        return;
    }
    let libra_val = env::var_os("LIBRA_TRACE");
    let git_val = env::var_os("GIT_TRACE");
    if libra_val.is_none() && git_val.is_none() {
        return;
    }
    emit_pack_objects_filter_trace_with_env(filter_spec, libra_val.as_deref(), git_val.as_deref());
}

fn emit_pack_objects_filter_trace_with_env(
    filter_spec: &str,
    libra_val: Option<&std::ffi::OsStr>,
    git_val: Option<&std::ffi::OsStr>,
) {
    let Some(raw) = libra_val.or(git_val) else {
        return;
    };
    let trimmed = raw.to_string_lossy();
    let trimmed = trimmed.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("no")
        || trimmed.eq_ignore_ascii_case("off")
    {
        return;
    }
    let sanitized: String = libra_core::utils::redact::redact_url_credentials(filter_spec)
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '\0'))
        .collect();
    let line = format!(
        "trace: run_command: git pack-objects --revs --thin --stdout --filter={sanitized}\n"
    );
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("2")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("yes")
        || trimmed.eq_ignore_ascii_case("on")
    {
        let _ = std::io::stderr().write_all(line.as_bytes());
        return;
    }
    let candidate = Path::new(raw);
    if candidate.is_absolute()
        && let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(candidate)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

#[derive(Debug, Clone)]
enum RepoType {
    GitRepo,
    LibraRepo,
}

const GIT_INFINITE_DEPTH: usize = 0x7fff_ffff;
const MAX_GIT_CONFIG_POLICY_BYTES: u64 = 1024 * 1024;

struct CustomUploadPackFetchParams<'a> {
    have: &'a [String],
    want: &'a [String],
    shallow: &'a [String],
    depth: Option<usize>,
    unshallow: bool,
    filter: Option<&'a ObjectFilter>,
}

#[derive(Debug, Clone)]
pub struct LocalClient {
    repo_path: PathBuf,
    source_type: RepoType,
    upload_pack: Option<String>,
}

static LOCAL_PROTOCOL_CWD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn local_protocol_cwd_lock() -> &'static Mutex<()> {
    LOCAL_PROTOCOL_CWD_LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(test)]
mod test_support {
    use std::{
        path::{Path, PathBuf},
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicU64, Ordering},
        },
    };

    use tokio::sync::oneshot;

    struct LocalProtocolCwdLockProbe {
        id: u64,
        repo_path: PathBuf,
        before_test_cwd_lock: Option<oneshot::Sender<()>>,
        after_local_protocol_lock: Option<oneshot::Sender<()>>,
    }

    static LOCAL_PROTOCOL_CWD_LOCK_PROBES: OnceLock<Mutex<Vec<LocalProtocolCwdLockProbe>>> =
        OnceLock::new();
    static NEXT_LOCAL_PROTOCOL_CWD_LOCK_PROBE_ID: AtomicU64 = AtomicU64::new(1);

    fn probes() -> &'static Mutex<Vec<LocalProtocolCwdLockProbe>> {
        LOCAL_PROTOCOL_CWD_LOCK_PROBES.get_or_init(|| Mutex::new(Vec::new()))
    }

    pub(super) struct LocalProtocolCwdLockProbeGuard {
        id: u64,
    }

    impl Drop for LocalProtocolCwdLockProbeGuard {
        fn drop(&mut self) {
            let mut probes = probes().lock().unwrap_or_else(|error| error.into_inner());
            if let Some(index) = probes.iter().position(|probe| probe.id == self.id) {
                probes.swap_remove(index);
            }
        }
    }

    pub(super) fn arm_local_protocol_cwd_lock_probe(
        repo_path: &Path,
    ) -> (
        LocalProtocolCwdLockProbeGuard,
        oneshot::Receiver<()>,
        oneshot::Receiver<()>,
    ) {
        let id = NEXT_LOCAL_PROTOCOL_CWD_LOCK_PROBE_ID.fetch_add(1, Ordering::Relaxed);
        let (before_test_cwd_lock_tx, before_test_cwd_lock_rx) = oneshot::channel();
        let (after_local_protocol_lock_tx, after_local_protocol_lock_rx) = oneshot::channel();
        let mut probes = probes().lock().unwrap_or_else(|error| error.into_inner());
        probes.push(LocalProtocolCwdLockProbe {
            id,
            repo_path: repo_path.to_path_buf(),
            before_test_cwd_lock: Some(before_test_cwd_lock_tx),
            after_local_protocol_lock: Some(after_local_protocol_lock_tx),
        });

        (
            LocalProtocolCwdLockProbeGuard { id },
            before_test_cwd_lock_rx,
            after_local_protocol_lock_rx,
        )
    }

    fn signal(repo_path: &Path, signal: impl FnOnce(&mut LocalProtocolCwdLockProbe)) {
        let mut probes = probes().lock().unwrap_or_else(|error| error.into_inner());
        if let Some(probe) = probes.iter_mut().find(|probe| probe.repo_path == repo_path) {
            signal(probe);
        }
    }

    pub(super) fn signal_before_test_cwd_lock(repo_path: &Path) {
        signal(repo_path, |probe| {
            if let Some(sender) = probe.before_test_cwd_lock.take() {
                let _ = sender.send(());
            }
        });
    }

    pub(super) fn signal_after_local_protocol_lock(repo_path: &Path) {
        signal(repo_path, |probe| {
            if let Some(sender) = probe.after_local_protocol_lock.take() {
                let _ = sender.send(());
            }
        });
    }

    pub(super) struct ResidencyProbe {
        current_resident: std::sync::atomic::AtomicUsize,
        peak_resident: std::sync::atomic::AtomicUsize,
        total_decoded: std::sync::atomic::AtomicUsize,
        spool_paths: Mutex<Vec<PathBuf>>,
    }

    impl ResidencyProbe {
        fn new() -> Self {
            Self {
                current_resident: std::sync::atomic::AtomicUsize::new(0),
                peak_resident: std::sync::atomic::AtomicUsize::new(0),
                total_decoded: std::sync::atomic::AtomicUsize::new(0),
                spool_paths: Mutex::new(Vec::new()),
            }
        }

        pub(super) fn on_entry_decoded(&self) {
            self.total_decoded.fetch_add(1, Ordering::Relaxed);
            let now = self.current_resident.fetch_add(1, Ordering::AcqRel) + 1;
            let mut peak = self.peak_resident.load(Ordering::Acquire);
            while now > peak {
                match self.peak_resident.compare_exchange_weak(
                    peak,
                    now,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(observed) => peak = observed,
                }
            }
        }

        pub(super) fn on_entry_consumed(&self) {
            let mut cur = self.current_resident.load(Ordering::Acquire);
            while cur > 0 {
                match self.current_resident.compare_exchange_weak(
                    cur,
                    cur - 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(observed) => cur = observed,
                }
            }
        }

        pub(super) fn record_spool_path(&self, path: PathBuf) {
            let mut paths = self
                .spool_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            paths.push(path);
        }

        pub(super) fn peak_resident(&self) -> usize {
            self.peak_resident.load(Ordering::Acquire)
        }

        pub(super) fn total_decoded(&self) -> usize {
            self.total_decoded.load(Ordering::Acquire)
        }

        pub(super) fn spool_paths(&self) -> Vec<PathBuf> {
            self.spool_paths
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }
    }

    struct ArmedResidencyProbe {
        repo_path: PathBuf,
        probe: std::sync::Arc<ResidencyProbe>,
    }

    static ACTIVE_RESIDENCY_PROBE: OnceLock<Mutex<Option<ArmedResidencyProbe>>> = OnceLock::new();

    fn residency_slot() -> &'static Mutex<Option<ArmedResidencyProbe>> {
        ACTIVE_RESIDENCY_PROBE.get_or_init(|| Mutex::new(None))
    }

    pub(super) struct ResidencyProbeGuard {
        probe: std::sync::Arc<ResidencyProbe>,
    }

    impl ResidencyProbeGuard {
        pub(super) fn probe(&self) -> &std::sync::Arc<ResidencyProbe> {
            &self.probe
        }
    }

    impl Drop for ResidencyProbeGuard {
        fn drop(&mut self) {
            let mut slot = residency_slot()
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *slot = None;
        }
    }

    pub(super) fn arm_residency_probe(repo_path: &Path) -> ResidencyProbeGuard {
        let probe = std::sync::Arc::new(ResidencyProbe::new());
        let mut slot = residency_slot()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *slot = Some(ArmedResidencyProbe {
            repo_path: repo_path.to_path_buf(),
            probe: std::sync::Arc::clone(&probe),
        });
        ResidencyProbeGuard { probe }
    }

    pub(super) fn active_residency_probe(
        repo_path: &Path,
    ) -> Option<std::sync::Arc<ResidencyProbe>> {
        residency_slot()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|armed| armed.repo_path == repo_path)
            .map(|armed| std::sync::Arc::clone(&armed.probe))
    }
}

/// RAII guard for temporarily switching the process current directory.
///
/// This supports an explicit `restore()` so callers can surface restore
/// failures on the success path, while `Drop` still restores the directory if
/// the surrounding future is cancelled or aborted.
struct RepoCurrentDirGuard {
    original_dir: PathBuf,
    restored: bool,
    restore_failure_logged: bool,
    #[cfg(any(test, feature = "test-support"))]
    _cwd_lock: libra_core::utils::test::CwdLockGuard,
}

impl RepoCurrentDirGuard {
    fn change_to(
        new_dir: &Path,
        #[cfg(any(test, feature = "test-support"))] cwd_lock: libra_core::utils::test::CwdLockGuard,
    ) -> Result<Self, IoError> {
        let original_dir = env::current_dir()?;
        env::set_current_dir(new_dir)?;
        Ok(Self {
            original_dir,
            restored: false,
            restore_failure_logged: false,
            #[cfg(any(test, feature = "test-support"))]
            _cwd_lock: cwd_lock,
        })
    }

    fn restore(&mut self) -> Result<(), IoError> {
        env::set_current_dir(&self.original_dir)?;
        self.restored = true;
        Ok(())
    }

    fn mark_restore_failure_logged(&mut self) {
        self.restore_failure_logged = true;
    }
}

impl Drop for RepoCurrentDirGuard {
    fn drop(&mut self) {
        if self.restored {
            return;
        }

        if let Err(error) = env::set_current_dir(&self.original_dir) {
            if self.restore_failure_logged {
                return;
            }

            self.restore_failure_logged = true;
            tracing::error!(
                restore_dir = %self.original_dir.display(),
                error = %error,
                "failed to restore working directory after local protocol operation"
            );
        }
    }
}

struct HashKindRestoreGuard {
    previous: HashKind,
}

impl HashKindRestoreGuard {
    fn switch_to(hash_kind: HashKind) -> Self {
        let previous = git_internal::hash::get_hash_kind();
        set_hash_kind(hash_kind);
        Self { previous }
    }
}

impl Drop for HashKindRestoreGuard {
    fn drop(&mut self) {
        set_hash_kind(self.previous);
    }
}

fn is_libra_storage_dir(dir: &Path) -> bool {
    dir.join("libra.db").try_exists().unwrap_or(false)
        || libra_core::storage::runtime::has_redb_storage_markers(dir)
}

impl ProtocolClient for LocalClient {
    fn from_url(url: &Url) -> Self {
        let path = url
            .to_file_path()
            .unwrap_or_else(|_| PathBuf::from(url.path()));
        Self {
            repo_path: path.clone(),
            source_type: {
                if is_libra_storage_dir(&path) || is_libra_storage_dir(&path.join(".libra")) {
                    RepoType::LibraRepo
                } else {
                    RepoType::GitRepo
                }
            },
            upload_pack: None,
        }
    }
}

impl LocalClient {
    /// Whether the source is a Libra repository (vs a plain Git repo). Object
    /// alternates auto-registration (lore.md 2.11) is gated on this — a Git
    /// source's `git gc` does not consult Libra's borrowers file.
    pub fn is_libra_source(&self) -> bool {
        matches!(self.source_type, RepoType::LibraRepo)
    }

    /// Configure a custom upload-pack command (`--upload-pack`/`-u` or
    /// `remote.<name>.uploadpack`, `CFP-09`).
    pub fn with_upload_pack(mut self, upload_pack: Option<String>) -> Self {
        self.upload_pack = upload_pack.filter(|s| !s.trim().is_empty());
        self
    }

    /// Whether this client executes a custom upload-pack subprocess rather
    /// than reading objects and refs in-process.
    pub fn uses_custom_upload_pack(&self) -> bool {
        self.upload_pack.is_some()
    }

    async fn with_repo_current_dir<T, E, F, Fut>(&self, operation: F) -> Result<T, E>
    where
        E: From<IoError>,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        // Local protocol operations mutate the process cwd, so serialize them
        // to avoid cross-task races while the repo-scoped cwd is active.
        #[cfg(test)]
        test_support::signal_before_test_cwd_lock(&self.repo_path);
        #[cfg(any(test, feature = "test-support"))]
        let test_cwd_lock = libra_core::utils::test::cwd_lock_guard();
        let _local_protocol_cwd_lock = local_protocol_cwd_lock().lock().await;
        #[cfg(test)]
        test_support::signal_after_local_protocol_lock(&self.repo_path);
        let mut guard = RepoCurrentDirGuard::change_to(
            &self.repo_path,
            #[cfg(any(test, feature = "test-support"))]
            test_cwd_lock,
        )
        .map_err(E::from)?;
        // This operation reads the SOURCE repository. Keep object storage and
        // other request-scoped reads on that source instead of the destination
        // invocation's pin, then restore it before returning to the caller.
        let request_scope = libra_core::internal::worktree_scope::WorktreeScope::override_scope(
            self.repo_path.clone(),
        );
        let result = operation().await;
        drop(request_scope);

        match guard.restore() {
            Ok(()) => result,
            Err(restore_error) => match result {
                Ok(_) => Err(E::from(restore_error)),
                Err(error) => {
                    guard.mark_restore_failure_logged();
                    tracing::error!(
                        repo_path = %self.repo_path.display(),
                        restore_dir = %guard.original_dir.display(),
                        error = %restore_error,
                        "failed to restore working directory after local protocol operation"
                    );
                    Err(error)
                }
            },
        }
    }

    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, IoError> {
        let path = path.as_ref();
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cur_dir().join(path)
        };
        if !absolute.try_exists().unwrap_or(false) {
            return Err(IoError::other(format!(
                "Local repository path does not exist: {}",
                absolute.display()
            )));
        }
        if absolute.join("objects").try_exists().unwrap_or(false)
            && !is_libra_storage_dir(&absolute.join(".libra"))
        {
            let is_libra_repo = is_libra_storage_dir(&absolute);
            let is_git_repo = absolute.join("HEAD").try_exists().unwrap_or(false);
            match (is_libra_repo, is_git_repo) {
                (true, false) => Ok(Self {
                    repo_path: absolute,
                    source_type: RepoType::LibraRepo,
                    upload_pack: None,
                }),
                (false, true) => Ok(Self {
                    repo_path: absolute,
                    source_type: RepoType::GitRepo,
                    upload_pack: None,
                }),
                _ => Err(IoError::other(format!(
                    "No valid Git directory structure found at: {}",
                    absolute.display()
                ))),
            }
        } else if absolute.join(".git/HEAD").try_exists().unwrap_or(false) {
            Ok(Self {
                repo_path: absolute.join(".git"),
                source_type: RepoType::GitRepo,
                upload_pack: None,
            })
        } else if is_libra_storage_dir(&absolute.join(".libra")) {
            Ok(Self {
                repo_path: absolute.join(".libra"),
                source_type: RepoType::LibraRepo,
                upload_pack: None,
            })
        } else if let Some(resolved_gitdir) =
            libra_core::utils::util::resolve_repo_gitdir(&absolute)
        {
            if is_libra_storage_dir(&resolved_gitdir) {
                Ok(Self {
                    repo_path: resolved_gitdir,
                    source_type: RepoType::LibraRepo,
                    upload_pack: None,
                })
            } else if resolved_gitdir.join("HEAD").try_exists().unwrap_or(false) {
                Ok(Self {
                    repo_path: resolved_gitdir,
                    source_type: RepoType::GitRepo,
                    upload_pack: None,
                })
            } else {
                Err(IoError::other(format!(
                    "No valid Git directory structure found at: {}",
                    absolute.display()
                )))
            }
        } else {
            Err(IoError::other(format!(
                "No valid Git directory structure found at: {}",
                absolute.display()
            )))
        }
    }

    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// Export this repo's dependency notes (lore.md 3.2) for cross-machine
    /// travel. Returns `(entries, warnings)` where each entry is
    /// `(annotated commit oid, adjacency document text)`. Because a Libra deps
    /// note is a loose blob + a SQLite `notes` row (not a commit-reachable
    /// object), it cannot ride the packfile; this reads the source's notes table
    /// and object store directly over the local protocol. Per-note
    /// fault-tolerant: a note whose blob is missing or not valid UTF-8 is
    /// warn-and-skipped, never fatal — a completed fetch must not abort after its
    /// refs are updated. A plain Git source has no Libra deps notes; it returns
    /// an empty set plus an honest "deferred" warning (network / foreign-Git
    /// notes travel is `_compatibility.md` D17).
    pub async fn export_deps_notes(
        &self,
    ) -> Result<(Vec<(String, String)>, Vec<String>), GitError> {
        match self.source_type {
            RepoType::GitRepo => Ok((
                Vec::new(),
                vec![
                    "dependency-note travel from a non-Libra (Git) source is not supported yet; \
                     the dependency graph was not fetched"
                        .to_string(),
                ],
            )),
            RepoType::LibraRepo => {
                self.with_repo_current_dir(|| async {
                    let repo_hash_kind =
                        self.repo_hash_kind().await.map_err(GitError::CustomError)?;
                    let _hash_guard = HashKindRestoreGuard::switch_to(repo_hash_kind);

                    // Enumerate every `refs/notes/deps` row on the source. A read
                    // failure (e.g. absent table) yields nothing to export rather
                    // than aborting the fetch.
                    let notes = match libra_core::internal::notes::list(
                        libra_core::internal::deps::REVISION_DEPS_NOTES_REF,
                        None,
                    )
                    .await
                    {
                        Ok(notes) => notes,
                        Err(e) => {
                            return Ok((
                                Vec::new(),
                                vec![format!(
                                    "could not enumerate dependency notes on the source: {e}"
                                )],
                            ));
                        }
                    };

                    let storage = ClientStorage::try_init(libra_core::utils::path::objects())?;
                    let mut entries: Vec<(String, String)> = Vec::new();
                    let mut warnings: Vec<String> = Vec::new();
                    for note in notes {
                        let Some(blob_hash) = note.note_hash else {
                            continue;
                        };
                        let blob_oid =
                            match libra_core::internal::object_format::parse_repo_oid(&blob_hash) {
                                Ok(oid) => oid,
                                Err(e) => {
                                    warnings.push(format!(
                                        "skipped source dependency note for {}: invalid blob id \
                                     {blob_hash}: {e}",
                                        note.annotated_object
                                    ));
                                    continue;
                                }
                            };
                        let bytes = match storage.get(&blob_oid) {
                            Ok(bytes) => bytes,
                            Err(e) => {
                                warnings.push(format!(
                                    "skipped source dependency note for {}: {e}",
                                    note.annotated_object
                                ));
                                continue;
                            }
                        };
                        match String::from_utf8(bytes) {
                            Ok(text) => entries.push((note.annotated_object, text)),
                            Err(_) => warnings.push(format!(
                                "skipped source dependency note for {}: content is not valid UTF-8",
                                note.annotated_object
                            )),
                        }
                    }
                    Ok((entries, warnings))
                })
                .await
            }
        }
    }

    fn libra_storage_dir(&self) -> PathBuf {
        if is_libra_storage_dir(&self.repo_path) {
            self.repo_path.clone()
        } else {
            self.repo_path.join(".libra")
        }
    }

    #[doc(hidden)]
    pub fn object_storage_dir(&self) -> PathBuf {
        match self.source_type {
            RepoType::GitRepo => self.repo_path.join("objects"),
            RepoType::LibraRepo => self.libra_storage_dir().join("objects"),
        }
    }

    pub(crate) fn shallow_file_path(&self) -> PathBuf {
        match self.source_type {
            RepoType::GitRepo => self.repo_path.join("shallow"),
            RepoType::LibraRepo => self.libra_storage_dir().join("shallow"),
        }
    }

    /// Resolve a full object ID directly against this local repository's object
    /// store, returning the target commit OID if `oid` is a commit or a tag
    /// chain peeling to a commit.
    #[doc(hidden)]
    pub fn resolve_commit_oid(&self, oid: &ObjectHash, hash_kind: HashKind) -> Option<ObjectHash> {
        let storage = ClientStorage::init_local_existing_with_alternates(self.object_storage_dir());
        let _hash_guard = HashKindRestoreGuard::switch_to(hash_kind);
        let mut current = *oid;
        for _ in 0..32 {
            match storage.get_object_type(&current) {
                Ok(ObjectType::Commit) => return Some(current),
                Ok(ObjectType::Tag) => {
                    let data = storage.get(&current).ok()?;
                    let tag_obj = Tag::from_bytes(&data, current).ok()?;
                    current = tag_obj.object_hash;
                }
                _ => return None,
            }
        }
        None
    }

    async fn repo_hash_kind(&self) -> Result<HashKind, String> {
        let storage_dir = self.libra_storage_dir();
        let backend =
            libra_core::storage::runtime::detect_repo_backend(&storage_dir).map_err(|err| {
                format!(
                    "failed to detect backend for local repository '{}': {err}",
                    storage_dir.display()
                )
            })?;
        let object_format = match backend {
            libra_core::storage::StorageBackendKind::Redb => {
                let store =
                    libra_core::storage::runtime::open_repo_config_store_read_only(&storage_dir)
                        .await
                        .map_err(|error| {
                            format!(
                                "failed to open local repository config store '{}': {error}",
                                storage_dir.display()
                            )
                        })?;
                ConfigKv::get_with_store(&*store, "core.objectformat")
                    .await
                    .map_err(|error| {
                        format!(
                            "failed to read core.objectformat from local repository '{}': {error}",
                            storage_dir.display()
                        )
                    })?
                    .map(|entry| entry.value)
                    .unwrap_or_else(|| "sha1".to_string())
            }
            libra_core::storage::StorageBackendKind::Sqlite => {
                let db_path = storage_dir.join(DATABASE);
                let db_conn = get_db_conn_instance_for_path(&db_path)
                    .await
                    .map_err(|error| {
                        format!(
                            "failed to open local repository database '{}': {error}",
                            db_path.display()
                        )
                    })?;
                ConfigKv::get_with_conn(&db_conn, "core.objectformat")
                    .await
                    .map_err(|error| {
                        format!(
                            "failed to read core.objectformat from local repository '{}': {error}",
                            db_path.display()
                        )
                    })?
                    .map(|entry| entry.value)
                    .unwrap_or_else(|| "sha1".to_string())
            }
        };

        libra_core::internal::object_format::parse_config_value(&object_format).map_err(|_| {
            format!(
                "unsupported object format '{object_format}' in local repository '{}'",
                storage_dir.display()
            )
        })
    }

    pub async fn discovery_reference(
        &self,
        service: ServiceType,
    ) -> Result<DiscoveryResult, GitError> {
        if !matches!(service, ServiceType::UploadPack | ServiceType::ReceivePack) {
            return Err(GitError::NetworkError(
                "Unsupported service type for local protocol".to_string(),
            ));
        }
        if matches!(service, ServiceType::UploadPack)
            && let Some(upload_pack) = self.upload_pack.as_deref()
        {
            return self.discover_via_custom_upload_pack(upload_pack).await;
        }
        match self.source_type {
            RepoType::GitRepo => {
                // In-process discovery: read the foreign Git repository's refs
                // directly instead of spawning `git-upload-pack --advertise-refs`.
                // Primary reject gate for sha256/unknown/unreadable lives in
                // `discover_remote_with_name` (FetchError); this path keeps the
                // typed error as an `io::Error` cause for defense in depth.
                let hash_kind = git_repo_hash_kind(&self.repo_path)
                    .map_err(|error| GitError::IOError(IoError::other(error)))?;
                let _hash_guard = HashKindRestoreGuard::switch_to(hash_kind);
                let (refs, mut capabilities) = read_git_repo_refs_and_symrefs(&self.repo_path)
                    .map_err(|error| {
                        GitError::NetworkError(format!(
                            "failed to read references from local repository '{}': {error}",
                            self.repo_path.display()
                        ))
                    })?;
                if matches!(service, ServiceType::ReceivePack)
                    && let Some(seed) = read_git_repo_receive_cert_nonce_seed(&self.repo_path)
                {
                    let now_secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let nonce =
                        super::local_push::generate_cert_nonce(&seed, &self.repo_path, now_secs);
                    capabilities.push(format!("push-cert={nonce}"));
                }
                Ok(DiscoveryResult {
                    refs,
                    capabilities,
                    shallow_boundaries: Vec::new(),
                    hash_kind,
                    version: super::ProtocolVersion::V0,
                })
            }
            RepoType::LibraRepo => {
                self.with_repo_current_dir(|| async {
                    let repo_hash_kind =
                        self.repo_hash_kind().await.map_err(GitError::CustomError)?;
                    let _hash_guard = HashKindRestoreGuard::switch_to(repo_hash_kind);

                    let local_branches = Branch::list_branches_result(None)
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let generic_refs = Branch::list_generic_refs_result()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;

                    let remote_configs = ConfigKv::all_remote_configs()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let mut remote_branches: Vec<_> = vec![];
                    for remote in remote_configs {
                        remote_branches.extend(
                            Branch::list_branches_result(Some(&remote.name))
                                .await
                                .map_err(|error| GitError::CustomError(error.to_string()))?,
                        );
                    }
                    let remote_heads = Head::list_all_remote_heads_result()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let mut remote_head_references = Vec::new();
                    let mut remote_head_capabilities = Vec::new();
                    for (remote, head) in remote_heads {
                        let name = format!("refs/remotes/{remote}/HEAD");
                        let Some(hash) = Branch::resolve_full_ref_oid_result(&name)
                            .await
                            .map_err(|error| GitError::CustomError(error.to_string()))?
                        else {
                            continue;
                        };
                        if let Head::Branch(target) = head {
                            let target = if target.starts_with("refs/") {
                                target
                            } else {
                                format!("refs/remotes/{remote}/{target}")
                            };
                            remote_head_capabilities.push(format!("symref={name}:{target}"));
                        }
                        remote_head_references.push(DiscRef {
                            _hash: hash.to_string(),
                            _ref: name,
                        });
                    }
                    let current_head = Head::current_result()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let head_commit = Head::current_commit_result()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let tags = tag::list()
                        .await
                        .map_err(|error| GitError::CustomError(error.to_string()))?;
                    let mut tag_references = Vec::new();
                    for tag in tags {
                        tag_references.extend(tag_refs(tag).await?);
                    }
                    // I1048-11: include Repository-only `namespace_reference` rows
                    // using their full `refs/namespaces/<ns>/...` names while
                    // keeping default branches/tags/HEAD untouched without a
                    // namespace prefix.
                    let mut namespace_references = Vec::new();
                    let storage_dir = if is_libra_storage_dir(&self.repo_path) {
                        self.repo_path.clone()
                    } else {
                        self.repo_path.join(".libra")
                    };
                    match libra_core::storage::runtime::detect_repo_backend(&storage_dir)
                        .map_err(|error| GitError::CustomError(error.to_string()))?
                    {
                        libra_core::storage::StorageBackendKind::Redb => {
                            // `namespace_reference` is SQLite-only (I1048-05/I1048-11);
                            // Redb repositories do not support `namespace_reference`
                            // storage or discovery, and `cloud restore` fails closed
                            // when attempting to restore namespaced refs into a Redb
                            // repository (`src/command/cloud/restore.rs`).
                        }
                        libra_core::storage::StorageBackendKind::Sqlite => {
                            let db_path = storage_dir.join(DATABASE);
                            let db_conn = get_db_conn_instance_for_path(&db_path)
                                .await
                                .map_err(|error| GitError::CustomError(error.to_string()))?;
                            let ns_rows =
                                super::namespace::list_all_namespace_refs_with_conn(&db_conn)
                                    .await
                                    .map_err(|error| GitError::CustomError(error.to_string()))?;
                            for entry in ns_rows {
                                let full_ref = entry.full_refname();
                                namespace_references.push(DiscRef {
                                    _hash: entry.target_oid.clone(),
                                    _ref: full_ref.clone(),
                                });
                                if entry.refname.starts_with("refs/tags/")
                                    && let Ok(oid) =
                                        libra_core::internal::object_format::parse_repo_oid(
                                            &entry.target_oid,
                                        )
                                    && let Ok(tag::TagObject::Tag(tag_object)) =
                                        tag::load_object_trait(&oid).await
                                {
                                    namespace_references.push(DiscRef {
                                        _hash: peel_tag_object_hash(
                                            tag_object.object_hash,
                                            &full_ref,
                                        )
                                        .await?,
                                        _ref: format!("{full_ref}^{{}}"),
                                    });
                                }
                            }
                        }
                    }
                    // Advertise `symref=HEAD:<target>` and object-format for
                    // non-SHA-1 repos only (sha1 remains the protocol default
                    // and stays unadvertised).
                    let mut capabilities = Vec::new();
                    if let Head::Branch(branch) = current_head {
                        capabilities.push(format!("symref=HEAD:refs/heads/{branch}"));
                    }
                    if !matches!(repo_hash_kind, HashKind::Sha1) {
                        capabilities.push(format!(
                            "object-format={}",
                            libra_core::internal::object_format::as_str(repo_hash_kind)
                        ));
                    }
                    capabilities.extend(remote_head_capabilities);
                    if matches!(service, ServiceType::ReceivePack)
                        && let Some(seed) = ConfigKv::get("receive.certNonceSeed")
                            .await
                            .ok()
                            .flatten()
                            .map(|e| e.value)
                            .filter(|s| !s.is_empty())
                    {
                        let now_secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let nonce = super::local_push::generate_cert_nonce(
                            &seed,
                            &self.repo_path,
                            now_secs,
                        );
                        capabilities.push(format!("push-cert={nonce}"));
                    }
                    let source_shallow =
                        ShallowSet::load_at_for_kind(&self.shallow_file_path(), repo_hash_kind)
                            .map_err(|error| {
                                GitError::CustomError(format!(
                                    "source shallow metadata is corrupt: {error}"
                                ))
                            })?;
                    let shallow_boundaries = source_shallow
                        .oids()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();
                    Ok(DiscoveryResult {
                        refs: local_branches
                            .into_iter()
                            .chain(remote_branches)
                            .map(Into::into)
                            .chain(remote_head_references)
                            .chain(generic_refs.into_iter().map(|(name, commit)| DiscRef {
                                _hash: commit.to_string(),
                                _ref: name,
                            }))
                            .chain(tag_references)
                            .chain(namespace_references)
                            .chain(head_commit.map(|x| x.to_string()).map(|hash| DiscRef {
                                _hash: hash,
                                _ref: reflog::HEAD.to_string(),
                            }))
                            .collect::<Vec<_>>(),
                        capabilities,
                        shallow_boundaries,
                        hash_kind: repo_hash_kind,
                        version: super::ProtocolVersion::V0,
                    })
                })
                .await
            }
        }
    }

    pub async fn fetch_objects(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        filter: Option<ObjectFilter>,
    ) -> Result<FetchStream, IoError> {
        self.fetch_objects_with_unshallow(have, want, shallow, depth, false, filter)
            .await
    }

    async fn validate_local_upload_pack_filter(
        &self,
        active_filter: &ObjectFilter,
    ) -> Result<(), IoError> {
        let policy = match self.source_type {
            RepoType::GitRepo => {
                load_git_upload_pack_filter_policy(&self.repo_path).map_err(IoError::other)?
            }
            RepoType::LibraRepo => {
                let storage_dir = self.libra_storage_dir();
                let backend = libra_core::storage::runtime::detect_repo_backend(&storage_dir)
                    .map_err(|err| {
                        IoError::other(format!(
                            "failed to detect backend for local repository '{}': {err}",
                            storage_dir.display()
                        ))
                    })?;
                load_libra_upload_pack_filter_policy(&storage_dir, backend, false)
                    .await
                    .map_err(IoError::other)?
            }
        };
        policy
            .validate_local_filter(active_filter, None)
            .map_err(IoError::other)
    }

    pub async fn fetch_objects_with_unshallow(
        &self,
        have: &[String],
        want: &[String],
        shallow: &[String],
        depth: Option<usize>,
        unshallow: bool,
        filter: Option<ObjectFilter>,
    ) -> Result<FetchStream, IoError> {
        if let Some(active_filter) = filter.as_ref() {
            emit_pack_objects_filter_trace(&active_filter.config_value());
            self.validate_local_upload_pack_filter(active_filter)
                .await?;
        }
        if let Some(upload_pack) = self.upload_pack.as_deref() {
            return self
                .fetch_via_custom_upload_pack(
                    upload_pack,
                    CustomUploadPackFetchParams {
                        have,
                        want,
                        shallow,
                        depth,
                        unshallow,
                        filter: filter.as_ref(),
                    },
                )
                .await;
        }
        match self.source_type {
            RepoType::GitRepo => {
                // In-process fetch: walk reachable OIDs into a temporary spool
                // file (O(1) entry residency), then decode in bounded batches
                // into the streaming pack encoder and frame directly into
                // sideband chunks on `FetchStream` (IG-05).
                let hash_kind = git_repo_hash_kind(&self.repo_path).map_err(IoError::other)?;
                // A strictly local store — never route a foreign repo's reads
                // through cloud storage or write objects back into it, while
                // still resolving any `objects/info/alternates` entries.
                let storage = ClientStorage::init_local_existing_with_alternates(
                    self.repo_path.join("objects"),
                );
                // Collect reachable OIDs synchronously with the foreign hash
                // kind active, then drop the (thread-local) guard before
                // spawning the async streaming pipeline so it is never held
                // across an `.await`.
                // `want` is already scoped by fetch's single-branch / refspec
                // plan (CL-05); this walk only truncates those tips by `--depth`.
                let (spool, new_shallow, unshallow_out) = {
                    let _hash_guard = HashKindRestoreGuard::switch_to(hash_kind);
                    collect_git_repo_object_spool(
                        &storage,
                        &self.repo_path,
                        want,
                        have,
                        shallow,
                        depth,
                        unshallow,
                        filter.as_ref(),
                        hash_kind,
                    )
                    .map_err(|error| {
                        IoError::other(format!(
                            "failed to assemble pack for '{}': {error}",
                            self.repo_path.display()
                        ))
                    })?
                };
                Ok(stream_git_repo_spool_to_fetch_response(
                    storage,
                    spool,
                    new_shallow,
                    unshallow_out,
                    hash_kind,
                    #[cfg(test)]
                    &self.repo_path,
                )?)
            }
            RepoType::LibraRepo => {
                self.with_repo_current_dir(|| async {
                    let repo_hash_kind = self.repo_hash_kind().await.map_err(IoError::other)?;
                    let _hash_guard = HashKindRestoreGuard::switch_to(repo_hash_kind);

                    let storage = ClientStorage::init_local_existing_with_alternates(
                        self.object_storage_dir(),
                    );
                    let source_shallow =
                        ShallowSet::load_at_for_kind(&self.shallow_file_path(), repo_hash_kind)
                            .map_err(|error| {
                                IoError::other(format!(
                                    "source shallow metadata is corrupt: {error}"
                                ))
                            })?;

                    let have_set: HashSet<String> = have.iter().cloned().collect();
                    let mut seen = have_set.clone();

                    // Classify each want. An annotated-tag object contributes the
                    // tag object(s) to the pack and resolves to a target commit;
                    // every other want is treated as a commit (lightweight tags
                    // and branch tips already point at commits). This lets a
                    // libra-native server honour `fetch --tags` of annotated tags.
                    // Requires git-internal >= 0.7.6 so a tag's id is the canonical
                    // hash of its `to_data()` (otherwise the receiver re-hashes to a
                    // different OID and the fetched `refs/tags/*` dangles).
                    let mut tag_entries: Vec<Entry> = Vec::new();
                    // Blob/tree wants are transferred verbatim: a promisor lazy
                    // fetch asks for exactly one object.
                    let mut direct_entries: Vec<Entry> = Vec::new();
                    let mut commit_targets: Vec<String> = Vec::new();
                    for want_hash in want {
                        let Ok(oid) =
                            libra_core::internal::object_format::parse_repo_oid(want_hash)
                        else {
                            commit_targets.push(want_hash.clone());
                            continue;
                        };
                        if let Some(entry) = direct_object_entry(&oid) {
                            if seen.insert(oid.to_string()) {
                                direct_entries.push(entry);
                            }
                            continue;
                        }
                        match tag::load_object_trait(&oid).await {
                            Ok(tag::TagObject::Tag(tag_obj)) => {
                                let mut current = tag_obj;
                                for _ in 0..32 {
                                    let target = current.object_hash;
                                    if seen.insert(current.id.to_string()) {
                                        tag_entries.push(Entry::from(current));
                                    }
                                    match tag::load_object_trait(&target).await {
                                        Ok(tag::TagObject::Tag(inner)) => current = inner,
                                        Ok(tag::TagObject::Commit(commit)) => {
                                            commit_targets.push(commit.id.to_string());
                                            break;
                                        }
                                        // Tag of a tree/blob, or a missing target.
                                        _ => break,
                                    }
                                }
                            }
                            _ => commit_targets.push(want_hash.clone()),
                        }
                    }

                    let mut commit_seeds = Vec::with_capacity(commit_targets.len());
                    for branch_hash in &commit_targets {
                        let oid = libra_core::internal::object_format::parse_hex_for_kind(
                            repo_hash_kind,
                            branch_hash,
                        )
                        .map_err(|error| {
                            IoError::other(format!(
                                "failed to walk reachable commits for '{branch_hash}': {error}"
                            ))
                        })?;
                        commit_seeds.push(oid);
                    }

                    let bypass_have_for_shallow =
                        unshallow || (depth.is_some() && !shallow.is_empty());
                    let walk_have_set = if bypass_have_for_shallow {
                        HashSet::new()
                    } else {
                        have_set
                    };

                    let (included, distances, graphs) = walk_git_commits_for_depth(
                        &storage,
                        &commit_seeds,
                        &walk_have_set,
                        depth,
                        &source_shallow,
                    )
                    .map_err(|error| {
                        if let [single] = commit_targets.as_slice() {
                            IoError::other(format!(
                                "failed to walk reachable commits for '{single}': {error}"
                            ))
                        } else {
                            IoError::other(format!("failed to walk reachable commits: {error}"))
                        }
                    })?;

                    let new_shallow = shallow_boundaries_for_depth(
                        &included,
                        &distances,
                        &graphs,
                        &walk_have_set,
                        depth,
                        &source_shallow,
                    );
                    let unshallow_out = compute_unshallow_boundaries(
                        shallow,
                        &new_shallow,
                        &included,
                        depth,
                        unshallow,
                        repo_hash_kind,
                    );

                    let mut included_oids: Vec<ObjectHash> = included.iter().copied().collect();
                    included_oids.sort_by_key(ToString::to_string);

                    let mut commit_entries: Vec<Entry> = Vec::new();
                    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();
                    for oid in included_oids {
                        if !seen.insert(oid.to_string()) {
                            continue;
                        }
                        let data = storage.get(&oid).map_err(|giterror| match giterror {
                            GitError::IOError(io_error) => io_error,
                            _ => IoError::other(format!("{giterror}")),
                        })?;
                        if let Some(graph) = graphs.get(&oid) {
                            tree_queue.push_back(graph.tree_id);
                        }
                        commit_entries.push(Entry {
                            obj_type: ObjectType::Commit,
                            data,
                            hash: oid,
                            chain_len: 0,
                        });
                    }

                    let mut tree_entries: Vec<Entry> = Vec::new();
                    let mut blob_entries: Vec<Entry> = Vec::new();
                    while let Some(tree_oid) = tree_queue.pop_front() {
                        if !seen.insert(tree_oid.to_string()) {
                            continue;
                        }
                        let data = storage.get(&tree_oid).map_err(|giterror| match giterror {
                            GitError::IOError(io_error) => io_error,
                            _ => IoError::other(format!("{giterror}")),
                        })?;
                        let tree =
                            Tree::from_bytes(&data, tree_oid).map_err(
                                |giterror| match giterror {
                                    GitError::IOError(io_error) => io_error,
                                    _ => IoError::other(format!("{giterror}")),
                                },
                            )?;
                        for item in &tree.tree_items {
                            match item.mode {
                                TreeItemMode::Tree => tree_queue.push_back(item.id),
                                // Gitlinks point at submodule commits in another repository.
                                TreeItemMode::Commit => {}
                                _ => {
                                    if seen.insert(item.id.to_string()) {
                                        let blob_data = storage.get(&item.id).map_err(
                                            |giterror| match giterror {
                                                GitError::IOError(io_error) => io_error,
                                                _ => IoError::other(format!("{giterror}")),
                                            },
                                        )?;
                                        blob_entries.push(Entry {
                                            obj_type: ObjectType::Blob,
                                            data: blob_data,
                                            hash: item.id,
                                            chain_len: 0,
                                        });
                                    }
                                }
                            }
                        }
                        tree_entries.push(Entry {
                            obj_type: ObjectType::Tree,
                            data,
                            hash: tree_oid,
                            chain_len: 0,
                        });
                    }

                    let mut exempt_oids: HashSet<ObjectHash> = HashSet::new();
                    for entry in &direct_entries {
                        exempt_oids.insert(entry.hash);
                    }
                    for entry in &tag_entries {
                        exempt_oids.insert(entry.hash);
                    }
                    for oid in &commit_seeds {
                        exempt_oids.insert(*oid);
                    }

                    let mut all_entries = Vec::new();
                    all_entries.extend(commit_entries);
                    all_entries.extend(tree_entries);
                    all_entries.extend(blob_entries);
                    all_entries.extend(tag_entries);
                    all_entries.extend(direct_entries);

                    let all_entries = match filter {
                        Some(filter) => apply_object_filter(all_entries, filter, &exempt_oids),
                        None => all_entries,
                    };
                    encode_entries_to_fetch_response(
                        all_entries,
                        new_shallow,
                        unshallow_out,
                        repo_hash_kind,
                    )
                    .await
                })
                .await
            }
        }
    }

    async fn discover_via_custom_upload_pack(
        &self,
        upload_pack: &str,
    ) -> Result<DiscoveryResult, GitError> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut child = spawn_custom_upload_pack(upload_pack, &self.repo_path)
            .await
            .map_err(|err| {
                GitError::NetworkError(format!(
                    "failed to spawn upload-pack '{upload_pack}': {err}"
                ))
            })?;
        let mut stdin = child.stdin.take().ok_or_else(|| {
            GitError::NetworkError("failed to capture upload-pack stdin".to_string())
        })?;
        let mut stdout = child.stdout.take().ok_or_else(|| {
            GitError::NetworkError("failed to capture upload-pack stdout".to_string())
        })?;
        let stderr_handle = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut limited = stderr.take(MAX_LOCAL_UPLOAD_PACK_STDERR_BYTES as u64);
                let _ = limited.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).trim().to_string()
            })
        });

        let adv_result = read_local_upload_pack_advertisement(&mut stdout).await;
        // Signal immediate end of negotiation so git-upload-pack exits cleanly.
        let _ = stdin.write_all(b"0000").await;
        let _ = stdin.shutdown().await;
        drop(stdin);
        drop(stdout);

        let status = tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, child.wait())
            .await
            .ok()
            .and_then(|res| res.ok());
        let stderr_text = match stderr_handle {
            Some(handle) => handle.await.unwrap_or_default(),
            None => String::new(),
        };

        let advertisement = match adv_result {
            Ok(bytes) => bytes,
            Err(err) => {
                let detail = format_upload_pack_failure(upload_pack, status, &stderr_text, &err);
                return Err(GitError::NetworkError(detail));
            }
        };

        if let Some(exit) = status
            && !exit.success()
            && advertisement.is_empty()
        {
            let detail = format_upload_pack_failure(
                upload_pack,
                Some(exit),
                &stderr_text,
                &IoError::other("upload-pack exited without sending references"),
            );
            return Err(GitError::NetworkError(detail));
        }

        super::parse_discovered_references(advertisement, ServiceType::UploadPack).map_err(|err| {
            if !stderr_text.is_empty() {
                GitError::NetworkError(format!(
                    "upload-pack '{upload_pack}' protocol error ({err}): {stderr_text}"
                ))
            } else {
                err
            }
        })
    }

    async fn fetch_via_custom_upload_pack(
        &self,
        upload_pack: &str,
        params: CustomUploadPackFetchParams<'_>,
    ) -> Result<FetchStream, IoError> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let CustomUploadPackFetchParams {
            have,
            want,
            shallow,
            depth,
            unshallow,
            filter,
        } = params;

        let mut child = spawn_custom_upload_pack(upload_pack, &self.repo_path)
            .await
            .map_err(|err| {
                IoError::other(format!(
                    "failed to spawn upload-pack '{upload_pack}': {err}"
                ))
            })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| IoError::other("failed to capture upload-pack stdin"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| IoError::other("failed to capture upload-pack stdout"))?;
        let stderr_handle = child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut limited = stderr.take(MAX_LOCAL_UPLOAD_PACK_STDERR_BYTES as u64);
                let _ = limited.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).trim().to_string()
            })
        });

        let advertisement = match read_local_upload_pack_advertisement(&mut stdout).await {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = child.kill().await;
                let status = child.wait().await.ok();
                let stderr_text = match stderr_handle {
                    Some(handle) => handle.await.unwrap_or_default(),
                    None => String::new(),
                };
                return Err(IoError::other(format_upload_pack_failure(
                    upload_pack,
                    status,
                    &stderr_text,
                    &err,
                )));
            }
        };

        let discovery = super::parse_discovered_references(advertisement, ServiceType::UploadPack)
            .map_err(|err| {
                IoError::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid upload-pack advertisement from '{upload_pack}': {err}"),
                )
            })?;
        let wire_depth = if unshallow {
            Some(GIT_INFINITE_DEPTH)
        } else {
            depth
        };
        let filter_spec = filter.map(ObjectFilter::config_value);
        let request = super::generate_upload_pack_content_with_capabilities_and_filter(
            have,
            want,
            shallow,
            wire_depth,
            &discovery.capabilities,
            filter_spec.as_deref(),
        )?;
        super::packet_trace::trace_pkt_line_bytes('>', &request);

        tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, stdin.write_all(&request))
            .await
            .map_err(|_| {
                IoError::new(
                    std::io::ErrorKind::TimedOut,
                    format!("upload-pack '{upload_pack}' stdin write timed out"),
                )
            })??;
        let _ = stdin.shutdown().await;
        drop(stdin);

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, IoError>>(32);
        let upload_pack_owned = upload_pack.to_string();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, stdout.read(&mut buf)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(n)) => {
                        if tx
                            .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                            .await
                            .is_err()
                        {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return;
                        }
                    }
                    Ok(Err(err)) => {
                        let _ = tx
                            .send(Err(IoError::other(format!(
                                "failed to read upload-pack '{upload_pack_owned}' stdout: {err}"
                            ))))
                            .await;
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return;
                    }
                    Err(_) => {
                        let _ = tx
                            .send(Err(IoError::new(
                                std::io::ErrorKind::TimedOut,
                                format!("upload-pack '{upload_pack_owned}' stdout timed out"),
                            )))
                            .await;
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return;
                    }
                }
            }
            drop(stdout);
            let status = tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, child.wait())
                .await
                .ok()
                .and_then(|res| res.ok());
            let stderr_text = match stderr_handle {
                Some(handle) => handle.await.unwrap_or_default(),
                None => String::new(),
            };
            if let Some(exit) = status
                && !exit.success()
            {
                let detail = format_upload_pack_failure(
                    &upload_pack_owned,
                    Some(exit),
                    &stderr_text,
                    &IoError::other("upload-pack exited with error"),
                );
                let _ = tx.send(Err(IoError::other(detail))).await;
            }
        });

        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }
}

const MAX_LOCAL_UPLOAD_PACK_ADVERTISEMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOCAL_UPLOAD_PACK_STDERR_BYTES: usize = 64 * 1024;
const LOCAL_UPLOAD_PACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn is_valid_posix_env_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUploadPackCommand {
    pub(crate) envs: Vec<(String, String)>,
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

/// Strictly tokenize a custom `upload-pack` / `receive-pack` command
/// specification into optional leading `KEY=VAL` environment assignments, an
/// executable program, and literal arguments without ever invoking a shell.
///
/// Supports POSIX single quotes (`'...'`), double quotes (`"..."`, strictly
/// literal except `\"` and `\\`, rejecting unescaped `$` and `` ` ``), and
/// backslash-escaped characters outside quotes (e.g. `\ ` in paths).
/// Rejects NUL/newline/carriage-return bytes, unquoted shell control
/// metacharacters (`;`, `|`, `&`, `$`, `` ` ``, `(`, `)`, `<`, `>`),
/// unterminated quotes/escapes, and missing/empty executables.
pub(crate) fn parse_upload_pack_command(spec: &str) -> Result<ParsedUploadPackCommand, IoError> {
    if spec.contains('\0') || spec.contains('\n') || spec.contains('\r') {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command contains disallowed control character",
        ));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command cannot be empty",
        ));
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QuoteState {
        Unquoted,
        Single,
        Double,
    }

    struct RawToken {
        value: String,
        unquoted_eq: Option<usize>,
    }

    let mut tokens: Vec<RawToken> = Vec::new();
    let mut state = QuoteState::Unquoted;
    let mut current = String::new();
    let mut in_token = false;
    let mut saw_quote_or_escape = false;
    let mut unquoted_eq: Option<usize> = None;

    let mut chars = trimmed.chars();
    while let Some(ch) = chars.next() {
        match state {
            QuoteState::Unquoted => match ch {
                ' ' | '\t' => {
                    if in_token {
                        tokens.push(RawToken {
                            value: std::mem::take(&mut current),
                            unquoted_eq,
                        });
                        in_token = false;
                        saw_quote_or_escape = false;
                        unquoted_eq = None;
                    }
                }
                '\'' => {
                    in_token = true;
                    saw_quote_or_escape = true;
                    state = QuoteState::Single;
                }
                '"' => {
                    in_token = true;
                    saw_quote_or_escape = true;
                    state = QuoteState::Double;
                }
                '\\' => {
                    let Some(escaped) = chars.next() else {
                        return Err(IoError::new(
                            std::io::ErrorKind::InvalidInput,
                            "upload-pack command has an unterminated escape sequence",
                        ));
                    };
                    in_token = true;
                    saw_quote_or_escape = true;
                    current.push(escaped);
                }
                ';' | '|' | '&' | '$' | '`' | '(' | ')' | '<' | '>' => {
                    return Err(IoError::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "upload-pack command contains disallowed shell metacharacter '{ch}'"
                        ),
                    ));
                }
                other => {
                    if other == '=' && !saw_quote_or_escape && unquoted_eq.is_none() {
                        unquoted_eq = Some(current.len());
                    }
                    in_token = true;
                    current.push(other);
                }
            },
            QuoteState::Single => {
                if ch == '\'' {
                    state = QuoteState::Unquoted;
                } else {
                    current.push(ch);
                }
            }
            QuoteState::Double => match ch {
                '"' => {
                    state = QuoteState::Unquoted;
                }
                '$' | '`' => {
                    return Err(IoError::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "upload-pack command contains disallowed shell expansion character '{ch}' inside double quotes"
                        ),
                    ));
                }
                '\\' => {
                    let Some(next) = chars.next() else {
                        return Err(IoError::new(
                            std::io::ErrorKind::InvalidInput,
                            "upload-pack command has an unterminated escape sequence inside double quotes",
                        ));
                    };
                    match next {
                        '"' | '\\' => current.push(next),
                        other => {
                            current.push('\\');
                            current.push(other);
                        }
                    }
                }
                other => current.push(other),
            },
        }
    }

    if state != QuoteState::Unquoted {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command has an unterminated quote",
        ));
    }
    if in_token {
        tokens.push(RawToken {
            value: current,
            unquoted_eq,
        });
    }

    let mut iter = tokens.into_iter().peekable();
    let mut envs = Vec::new();
    while let Some(tok) = iter.peek() {
        if let Some(eq_idx) = tok.unquoted_eq
            && is_valid_posix_env_name(&tok.value[..eq_idx])
        {
            let tok = iter.next().ok_or_else(|| {
                IoError::new(
                    std::io::ErrorKind::InvalidInput,
                    "upload-pack command is missing an executable",
                )
            })?;
            let key = tok.value[..eq_idx].to_string();
            let val = tok.value[eq_idx + 1..].to_string();
            envs.push((key, val));
        } else {
            break;
        }
    }

    let Some(program_tok) = iter.next() else {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command is missing an executable",
        ));
    };
    if program_tok.value.is_empty() {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command executable cannot be empty",
        ));
    }
    let args = iter.map(|t| t.value).collect();
    Ok(ParsedUploadPackCommand {
        envs,
        program: program_tok.value,
        args,
    })
}

#[cfg(windows)]
fn parse_local_upload_pack_command(spec: &str) -> Result<ParsedUploadPackCommand, IoError> {
    if spec.contains(['\0', '\r', '\n']) {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command contains disallowed control character",
        ));
    }
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command cannot be empty",
        ));
    }
    reject_windows_upload_pack_metacharacters(trimmed)?;
    let tokens = libra_core::utils::command_line::split_windows_command_line(trimmed)
        .map_err(|error| IoError::new(std::io::ErrorKind::InvalidInput, error))?;
    let mut iter = tokens.into_iter().peekable();
    let mut envs = Vec::new();
    while let Some(token) = iter.peek() {
        let Some((key, _)) = token.split_once('=') else {
            break;
        };
        if !is_valid_posix_env_name(key) {
            break;
        }
        let token = iter.next().ok_or_else(|| {
            IoError::new(
                std::io::ErrorKind::InvalidInput,
                "upload-pack command is missing an executable",
            )
        })?;
        let (key, value) = token.split_once('=').ok_or_else(|| {
            IoError::new(
                std::io::ErrorKind::InvalidInput,
                "upload-pack command has an invalid environment assignment",
            )
        })?;
        envs.push((key.to_string(), value.to_string()));
    }
    let program = iter.next().ok_or_else(|| {
        IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command is missing an executable",
        )
    })?;
    if program.is_empty() {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "upload-pack command executable cannot be empty",
        ));
    }
    Ok(ParsedUploadPackCommand {
        envs,
        program,
        args: iter.collect(),
    })
}

#[cfg(windows)]
fn reject_windows_upload_pack_metacharacters(spec: &str) -> Result<(), IoError> {
    let mut in_quotes = false;
    let mut chars = spec.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '\\' => {
                let mut backslashes = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    backslashes += 1;
                }
                if chars.peek() == Some(&'"') {
                    chars.next();
                    if backslashes.is_multiple_of(2) {
                        in_quotes = !in_quotes;
                    }
                }
            }
            ';' | '|' | '&' | '(' | ')' | '<' | '>' if !in_quotes => {
                return Err(IoError::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("upload-pack command contains disallowed shell metacharacter '{ch}'"),
                ));
            }
            '$' | '`' => {
                return Err(IoError::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "upload-pack command contains disallowed shell expansion character '{ch}'"
                    ),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn parse_local_upload_pack_command(spec: &str) -> Result<ParsedUploadPackCommand, IoError> {
    parse_upload_pack_command(spec)
}

#[cfg(windows)]
fn build_windows_upload_pack_command(
    program: &str,
    args: &[std::ffi::OsString],
) -> std::io::Result<tokio::process::Command> {
    use std::ffi::OsStr;

    use libra_core::utils::{
        command_line::resolve_windows_executable,
        shell_cmd::{escape_windows_cmd_arg, format_windows_shell_command},
        windows_process::CREATE_NO_WINDOW,
    };

    let resolved =
        resolve_windows_executable(program).unwrap_or_else(|| std::path::PathBuf::from(program));
    let is_batch = resolved
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
        });
    let mut cmd = if is_batch {
        let program_text = resolved.to_string_lossy();
        let escaped_program = escape_windows_cmd_arg(&program_text).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
        })?;
        let full = format_windows_shell_command(&escaped_program, args).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
        })?;
        let mut cmd = tokio::process::Command::new("cmd.exe");
        cmd.arg("/V:OFF")
            .arg("/S")
            .arg("/C")
            .raw_arg(format!("\"{full}\""));
        cmd
    } else {
        let mut cmd = tokio::process::Command::new(&resolved);
        cmd.args(args);
        cmd
    };
    cmd.creation_flags(CREATE_NO_WINDOW);
    Ok(cmd)
}

async fn spawn_custom_upload_pack(
    upload_pack: &str,
    repo_path: &Path,
) -> Result<tokio::process::Child, IoError> {
    let parsed = parse_local_upload_pack_command(upload_pack)?;
    let mut args: Vec<std::ffi::OsString> = parsed
        .args
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect();
    args.push(repo_path.as_os_str().to_os_string());
    #[cfg(windows)]
    let mut cmd = build_windows_upload_pack_command(&parsed.program, &args)?;
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = tokio::process::Command::new(parsed.program);
        cmd.args(&args);
        cmd
    };
    cmd.envs(parsed.envs);

    // Force v0 negotiation so custom upload-pack executables match `parse_discovered_references`.
    cmd.env_remove("GIT_PROTOCOL");
    cmd.stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut attempts = 0u8;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 10 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn read_local_upload_pack_advertisement<R: tokio::io::AsyncRead + Unpin>(
    stdout: &mut R,
) -> Result<Bytes, IoError> {
    use tokio::io::AsyncReadExt as _;

    let mut buf = BytesMut::new();
    loop {
        let mut len_buf = [0u8; 4];
        let header_res = tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, async {
            let mut received = 0usize;
            while received < 4 {
                let n = stdout.read(&mut len_buf[received..]).await?;
                if n == 0 {
                    return if received == 0 && buf.is_empty() {
                        Err(IoError::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "upload-pack closed stdout before sending advertisement",
                        ))
                    } else if received == 0 {
                        Ok(false)
                    } else {
                        Err(IoError::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "truncated pkt-line header from upload-pack",
                        ))
                    };
                }
                received += n;
            }
            Ok(true)
        })
        .await
        .map_err(|_| {
            IoError::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for upload-pack advertisement",
            )
        })??;

        if !header_res {
            break;
        }
        let len_str = std::str::from_utf8(&len_buf).map_err(|_| {
            IoError::new(
                std::io::ErrorKind::InvalidData,
                "invalid non-UTF-8 pkt-line length from upload-pack",
            )
        })?;
        let pkt_len = usize::from_str_radix(len_str, 16).map_err(|_| {
            IoError::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid pkt-line length '{len_str}' from upload-pack"),
            )
        })?;
        if pkt_len == 0 {
            buf.extend_from_slice(&len_buf);
            break;
        }
        if !(4..=65520).contains(&pkt_len) {
            return Err(IoError::new(
                std::io::ErrorKind::InvalidData,
                format!("pkt-line length {pkt_len} out of protocol bounds"),
            ));
        }
        if buf.len().saturating_add(pkt_len) > MAX_LOCAL_UPLOAD_PACK_ADVERTISEMENT_BYTES {
            return Err(IoError::new(
                std::io::ErrorKind::InvalidData,
                "upload-pack advertisement exceeds 16 MiB safety limit",
            ));
        }
        buf.extend_from_slice(&len_buf);
        let payload_len = pkt_len - 4;
        if payload_len > 0 {
            let mut payload = vec![0u8; payload_len];
            tokio::time::timeout(LOCAL_UPLOAD_PACK_TIMEOUT, stdout.read_exact(&mut payload))
                .await
                .map_err(|_| {
                    IoError::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out reading upload-pack advertisement payload",
                    )
                })??;
            buf.extend_from_slice(&payload);
        }
    }
    Ok(buf.freeze())
}

fn format_upload_pack_failure(
    upload_pack: &str,
    status: Option<std::process::ExitStatus>,
    stderr_text: &str,
    err: &IoError,
) -> String {
    let status_part = match status {
        Some(exit) => format!(" ({exit})"),
        None => String::new(),
    };
    if stderr_text.is_empty() {
        format!("custom upload-pack '{upload_pack}' failed{status_part}: {err}")
    } else {
        format!("custom upload-pack '{upload_pack}' failed{status_part}: {stderr_text}")
    }
}

/// Fail-closed discovery errors for a foreign Git repository's `config`
/// (B3-12 / ADR-B3-01). Distinct from Convert's [`GitSourceObjectFormatError`]
/// so clone/fetch/pull can map stable codes without folding into generic
/// `GitError` / `LBR-NET-002`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitSourceConfigError {
    /// `objectformat` is unknown, corrupt, or set without
    /// `core.repositoryformatversion = 1`.
    #[error("local Git source config object format is unknown or corrupt: {detail}")]
    UnknownOrCorrupt { detail: String },
    /// The Git `config` file could not be read.
    #[error("local Git source config is unreadable: {detail}")]
    Unreadable { detail: String },
}

/// Read `objectformat` from a foreign Git repository's `config` with strict
/// fail-closed semantics (B3-12).
///
/// Missing `objectformat` → [`HashKind::Sha1`]. Unknown/corrupt/unreadable
/// values return [`GitSourceConfigError`] (never default to Sha1). Callers that
/// must reject Git SHA-256 sources (clone/fetch/pull) check for
/// [`HashKind::Sha256`] after a successful parse.
#[doc(hidden)]
pub fn git_repo_hash_kind(repo_path: &Path) -> Result<HashKind, GitSourceConfigError> {
    read_git_source_objectformat(repo_path).map_err(|error| match error {
        GitSourceObjectFormatError::Unreadable(detail) => {
            GitSourceConfigError::Unreadable { detail }
        }
        GitSourceObjectFormatError::UnknownValue(value) => GitSourceConfigError::UnknownOrCorrupt {
            detail: format!(
                "source Git repository has unsupported extensions.objectformat '{value}'"
            ),
        },
        GitSourceObjectFormatError::ExtensionWithoutV1 => GitSourceConfigError::UnknownOrCorrupt {
            detail: "source Git repository sets extensions.objectformat without \
                     core.repositoryformatversion=1"
                .to_string(),
        },
        GitSourceObjectFormatError::Corrupt(detail) => {
            GitSourceConfigError::UnknownOrCorrupt { detail }
        }
    })
}

/// Fail-closed Convert preflight errors for a foreign Git `config` text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSourceObjectFormatError {
    /// `[extensions] objectformat` present but `repositoryformatversion` is not 1.
    ExtensionWithoutV1,
    /// Value is not an exact lowercase `sha1` / `sha256` (Git has no blake3).
    UnknownValue(String),
    /// Config text could not be interpreted as Git config for this key.
    Corrupt(String),
    /// The Git `config` file could not be read.
    Unreadable(String),
}

/// Strictly parse a foreign Git `config` blob for Convert object-format preflight.
///
/// Rules (ADR-B3-01 / B3-01; aligned with git `read_repository_format`):
/// - does **not** follow `include` / `includeIf`;
/// - `[extensions] objectformat` is only meaningful when
///   `core.repositoryformatversion = 1`; if the key is present otherwise → error;
/// - unknown values fail closed (never default to Sha1);
/// - missing `objectformat` → [`HashKind::Sha1`].
pub fn parse_git_source_objectformat(
    config_text: &str,
) -> Result<HashKind, GitSourceObjectFormatError> {
    let mut section = String::new();
    let mut repo_format_version: Option<String> = None;
    let mut object_format: Option<String> = None;

    for raw in config_text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let inner = &line[1..line.len() - 1];
            // Strip subsection quotes: [extensions "foo"] → extensions
            section = inner
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim().trim_matches('"').to_string();
        match (section.as_str(), key.as_str()) {
            ("core", "repositoryformatversion") => {
                repo_format_version = Some(value);
            }
            ("extensions", "objectformat") => {
                // Last value wins (Git).
                object_format = Some(value.to_ascii_lowercase());
            }
            _ => {}
        }
    }

    let Some(format) = object_format else {
        return Ok(HashKind::Sha1);
    };

    let version = repo_format_version.as_deref().unwrap_or("");
    if version != "1" {
        return Err(GitSourceObjectFormatError::ExtensionWithoutV1);
    }

    // Git has no blake3 object format; accept only sha1/sha256 via the shared
    // helper (eliminates independent string arms in this module — GC-B3-01 / B3-12).
    let kind = libra_core::internal::object_format::parse_config_value(&format)
        .map_err(|_| GitSourceObjectFormatError::UnknownValue(format.clone()))?;
    if matches!(kind, HashKind::Blake3) {
        return Err(GitSourceObjectFormatError::UnknownValue(format));
    }
    Ok(kind)
}

/// Read + strictly parse a foreign Git repository's object format for Convert.
#[doc(hidden)]
pub fn read_git_source_objectformat(
    repo_path: &Path,
) -> Result<HashKind, GitSourceObjectFormatError> {
    let path = repo_path.join("config");
    let text = fs::read_to_string(&path).map_err(|error| {
        GitSourceObjectFormatError::Unreadable(format!("cannot read '{}': {error}", path.display()))
    })?;
    parse_git_source_objectformat(&text)
}

/// Read every ref a foreign Git repository advertises. Tag auto-follow only
/// needs the refs, while discovery also consumes the symbolic-ref capabilities.
fn read_git_repo_refs(repo_path: &Path) -> std::io::Result<Vec<DiscRef>> {
    Ok(read_git_repo_refs_and_symrefs(repo_path)?.0)
}

/// Read loose `refs/**`, `packed-refs`, and symbolic/detached `HEAD`. Loose refs
/// win over packed entries of the same name. Symbolic refs resolve to a direct
/// OID through at most 32 hops; protocol v0 advertises only the HEAD symref.
fn read_git_repo_refs_and_symrefs(
    repo_path: &Path,
) -> std::io::Result<(Vec<DiscRef>, Vec<String>)> {
    // BTreeMap keeps the advertisement deterministic.
    let mut refs: BTreeMap<String, String> = BTreeMap::new();
    let mut symrefs: BTreeMap<String, String> = BTreeMap::new();

    let refs_root = repo_path.join("refs");
    collect_loose_refs(&refs_root, &refs_root, &mut refs, &mut symrefs)?;

    if let Ok(text) = fs::read_to_string(repo_path.join("packed-refs")) {
        for line in text.lines() {
            let line = line.trim();
            // `^<oid>` peel lines are ignored — the peel is always derived from
            // the *advertised* tag object below, so a packed peel can never be
            // applied to a loose tag that shadows the packed entry.
            if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((oid, name)) = line.split_once(' ') {
                refs.entry(name.trim().to_string())
                    .or_insert_with(|| oid.trim().to_string());
            }
        }
    }

    // Loose refs may be symbolic (for example refs/remotes/origin/HEAD).
    // Resolve them only after packed refs are merged so a loose symref can
    // point at either loose or packed storage. Never advertise the literal
    // `ref: ...` directive as an object id.
    let resolved = symrefs
        .keys()
        .map(|name| (name.clone(), resolve_git_ref_oid(name, &refs, &symrefs)))
        .collect::<Vec<_>>();
    for (name, oid) in resolved {
        if let Some(oid) = oid {
            refs.insert(name, oid);
        } else {
            // A loose symref shadows a packed ref even when its target is absent
            // or cyclic; neither the literal `ref:` text nor the packed OID is
            // a valid advertisement for it.
            refs.remove(&name);
        }
    }

    let mut capabilities = Vec::new();
    let mut out: Vec<DiscRef> = refs
        .iter()
        .map(|(name, oid)| DiscRef {
            _hash: oid.clone(),
            _ref: name.clone(),
        })
        .collect();

    // Advertise the peeled commit of every annotated tag as `<ref>^{}`, like
    // `git-upload-pack`. Always dereference the *advertised* tag object through
    // the (strictly local) object store, so loose/packed shadowing is correct.
    let storage = ClientStorage::init_local_existing_with_alternates(repo_path.join("objects"));
    let tag_refs: Vec<(String, String)> = out
        .iter()
        .filter(|r| r._ref.starts_with("refs/tags/"))
        .map(|r| (r._ref.clone(), r._hash.clone()))
        .collect();
    for (name, oid) in tag_refs {
        if let Some(target) = peel_tag(&storage, &oid)
            && target != oid
        {
            out.push(DiscRef {
                _hash: target,
                _ref: format!("{name}^{{}}"),
            });
        }
    }

    // HEAD: a `ref: <target>` symref resolves through the same bounded chain as
    // refs/**; a bare oid is a detached HEAD.
    if let Ok(head) = fs::read_to_string(repo_path.join("HEAD")) {
        let head = head.trim();
        if let Some(target) = head.strip_prefix("ref: ") {
            let target = target.trim();
            capabilities.push(format!("symref=HEAD:{target}"));
            if let Some(hash) = resolve_git_ref_oid(target, &refs, &symrefs) {
                out.insert(
                    0,
                    DiscRef {
                        _hash: hash,
                        _ref: reflog::HEAD.to_string(),
                    },
                );
            }
        } else if !head.is_empty() {
            out.insert(
                0,
                DiscRef {
                    _hash: head.to_string(),
                    _ref: reflog::HEAD.to_string(),
                },
            );
        }
    }

    Ok((out, capabilities))
}

/// Resolve a foreign Git ref without ever exposing symbolic-ref contents as an
/// object id. A repeated name or more than 32 hops fails closed for that ref.
fn resolve_git_ref_oid(
    name: &str,
    refs: &BTreeMap<String, String>,
    symrefs: &BTreeMap<String, String>,
) -> Option<String> {
    let mut current = name;
    let mut seen = HashSet::new();
    for _ in 0..32 {
        if !seen.insert(current.to_string()) {
            return None;
        }
        if let Some(target) = symrefs.get(current) {
            current = target;
            continue;
        }
        return refs
            .get(current)
            .map(|oid| oid.trim().to_string())
            .filter(|oid| !oid.is_empty());
    }
    None
}

/// Dereference an annotated tag (following nested tags) to its final non-tag
/// object id, reading from a strictly local store. Returns `None` on any read
/// failure so a malformed tag never breaks the whole advertisement.
fn peel_tag(storage: &ClientStorage, oid: &str) -> Option<String> {
    let mut current = libra_core::internal::object_format::parse_repo_oid(oid).ok()?;
    for _ in 0..32 {
        match storage.get_object_type(&current) {
            Ok(ObjectType::Tag) => {
                let tag = Tag::from_bytes(&storage.get(&current).ok()?, current).ok()?;
                current = tag.object_hash;
            }
            Ok(_) => return Some(current.to_string()),
            Err(_) => return None,
        }
    }
    None
}

/// Read `receive.certNonceSeed` from a foreign Git repository's `config` file.
#[doc(hidden)]
pub fn read_git_repo_receive_cert_nonce_seed(repo_path: &Path) -> Option<String> {
    let config_path = if repo_path.join("config").is_file() {
        repo_path.join("config")
    } else {
        repo_path.join(".git").join("config")
    };
    let contents = fs::read_to_string(config_path).ok()?;
    let mut in_receive = false;
    let mut result = None;
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line[1..line.len() - 1].trim();
            in_receive = section.eq_ignore_ascii_case("receive");
            continue;
        }
        if in_receive
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("certnonceseed")
        {
            let val = v.trim().trim_matches('"').to_string();
            if !val.is_empty() {
                result = Some(val);
            }
        }
    }
    result
}

/// Recursively collect loose refs under `dir` into `out`, keyed by their full
/// `refs/…` name. Symbolic-ref directives remain as values until
/// `resolve_git_ref_oid` can resolve them against the merged ref set.
fn collect_loose_refs(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, String>,
    symrefs: &mut BTreeMap<String, String>,
) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            collect_loose_refs(root, &path, out, symrefs)?;
        } else if let Ok(rel) = path.strip_prefix(root) {
            let value = fs::read_to_string(&path)?.trim().to_string();
            if value.is_empty() {
                continue;
            }
            let name = format!("refs/{}", rel.to_string_lossy().replace('\\', "/"));
            if let Some(target) = value.strip_prefix("ref: ") {
                let target = target.trim();
                if target.is_empty() {
                    continue;
                }
                symrefs.insert(name.clone(), target.to_string());
            }
            out.insert(name, value);
        }
    }
    Ok(())
}

/// Bounded channel capacity between the OID spool decoder and `PackEncoder`
/// (≤ 1 000 per IG-05 / M-MEM R2).
const GIT_REPO_STREAM_CHANNEL_CAPACITY: usize =
    libra_core::internal::pack_writer::STREAM_CHANNEL_CAPACITY;

/// Number of `(ObjectHash, ObjectType)` records read from the OID spool per
/// batch before decoding and feeding into the bounded channel.
const GIT_REPO_DECODE_BATCH_SIZE: usize = 64;

/// Maximum sideband channel-1 payload size per pkt-line frame (≤ 65 500 B).
const SIDEBAND_CHUNK_SIZE: usize = 65_500;

fn encode_object_type_tag(obj_type: ObjectType) -> Result<u8, IoError> {
    match obj_type {
        ObjectType::Commit => Ok(1),
        ObjectType::Tree => Ok(2),
        ObjectType::Blob => Ok(3),
        ObjectType::Tag => Ok(4),
        other => Err(IoError::other(format!(
            "cannot spool object of unsupported type {other:?}"
        ))),
    }
}

fn decode_object_type_tag(tag: u8) -> Result<ObjectType, IoError> {
    match tag {
        1 => Ok(ObjectType::Commit),
        2 => Ok(ObjectType::Tree),
        3 => Ok(ObjectType::Blob),
        4 => Ok(ObjectType::Tag),
        other => Err(IoError::other(format!(
            "corrupt OID spool record type tag {other}"
        ))),
    }
}

/// Temporary on-disk spool of `(ObjectHash, ObjectType)` records written during
/// GitRepo object discovery so we count `total_objects` in O(1) memory without
/// holding full `Vec<(ObjectHash, ObjectType)>` or `Vec<Entry>`.
///
/// Field ordering guarantees `writer` closes before `temp_path` unlinks on drop.
struct OidSpoolWriter {
    writer: BufWriter<fs::File>,
    temp_path: tempfile::TempPath,
    hash_kind: HashKind,
    total_objects: usize,
}

impl OidSpoolWriter {
    fn new(hash_kind: HashKind, #[cfg(test)] repo_path: &Path) -> Result<Self, IoError> {
        let tmp = tempfile::Builder::new()
            .prefix("libra-git-oids-")
            .tempfile()?;
        let (file, temp_path) = tmp.into_parts();
        #[cfg(test)]
        if let Some(probe) = test_support::active_residency_probe(repo_path) {
            probe.record_spool_path(temp_path.to_path_buf());
        }
        Ok(Self {
            writer: BufWriter::with_capacity(64 * 1024, file),
            temp_path,
            hash_kind,
            total_objects: 0,
        })
    }

    fn push(&mut self, oid: ObjectHash, obj_type: ObjectType) -> Result<(), IoError> {
        let tag = encode_object_type_tag(obj_type)?;
        let raw = oid.as_ref();
        if raw.len() != self.hash_kind.size() {
            return Err(IoError::other(format!(
                "object id {oid} length {} does not match expected hash length {}",
                raw.len(),
                self.hash_kind.size()
            )));
        }
        self.writer.write_all(&[tag])?;
        self.writer.write_all(raw)?;
        self.total_objects += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<OidSpool, IoError> {
        self.writer.flush()?;
        drop(self.writer);
        Ok(OidSpool {
            temp_path: self.temp_path,
            hash_kind: self.hash_kind,
            total_objects: self.total_objects,
        })
    }
}

/// Finalized temporary OID spool file; automatically unlinked on drop.
struct OidSpool {
    temp_path: tempfile::TempPath,
    hash_kind: HashKind,
    total_objects: usize,
}

impl OidSpool {
    fn total_objects(&self) -> usize {
        self.total_objects
    }

    fn open_reader(self) -> Result<OidSpoolReader, IoError> {
        let file = fs::File::open(&self.temp_path)?;
        Ok(OidSpoolReader {
            reader: BufReader::with_capacity(64 * 1024, file),
            _temp_path: self.temp_path,
            hash_kind: self.hash_kind,
            remaining: self.total_objects,
        })
    }
}

/// Streaming sequential reader over [`OidSpool`].
///
/// Field ordering ensures `reader` closes before `_temp_path` unlinks on drop.
struct OidSpoolReader {
    reader: BufReader<fs::File>,
    _temp_path: tempfile::TempPath,
    hash_kind: HashKind,
    remaining: usize,
}

impl OidSpoolReader {
    fn read_batch(
        &mut self,
        max_batch: usize,
        out: &mut Vec<(ObjectHash, ObjectType)>,
    ) -> Result<usize, IoError> {
        out.clear();
        let count = self.remaining.min(max_batch);
        let hash_len = self.hash_kind.size();
        let mut record = [0_u8; 33]; // 1-byte type tag + up to 32-byte hash
        let record_slice = &mut record[..1 + hash_len];
        for _ in 0..count {
            self.reader.read_exact(record_slice)?;
            let obj_type = decode_object_type_tag(record_slice[0])?;
            let oid = ObjectHash::from_bytes_for_kind(self.hash_kind, &record_slice[1..])
                .map_err(|error| IoError::other(format!("corrupt OID spool hash: {error}")))?;
            out.push((oid, obj_type));
            self.remaining -= 1;
        }
        Ok(count)
    }
}

/// Walk a foreign Git repository's object store and spool every reachable
/// `(ObjectHash, ObjectType)` the client needs into a temporary file: the
/// wanted commits and their ancestors (minus `have`, bounded by `depth`),
/// every tree and blob they reference (respecting `filter`), and any annotated
/// tag objects (peeled to their target commit). Reads exclusively from
/// `storage` (the foreign `.git/objects`), never the current Libra repository.
///
/// Depth uses ADR-CL-02: shortest distance from any want, then one boundary
/// pass after the union. A commit is a shallow boundary when at least one
/// parent was not sent, or when a root sits exactly on the depth cutoff.
#[allow(clippy::too_many_arguments)]
fn collect_git_repo_object_spool(
    storage: &ClientStorage,
    repo_path: &Path,
    want: &[String],
    have: &[String],
    client_shallow: &[String],
    depth: Option<usize>,
    unshallow: bool,
    filter: Option<&ObjectFilter>,
    hash_kind: HashKind,
) -> Result<(OidSpool, Vec<String>, Vec<String>), GitError> {
    let have_set: HashSet<String> = have.iter().cloned().collect();
    let mut seen: HashSet<ObjectHash> = have
        .iter()
        .filter_map(|hex| {
            libra_core::internal::object_format::parse_hex_for_kind(hash_kind, hex).ok()
        })
        .collect();
    let mut spool = OidSpoolWriter::new(
        hash_kind,
        #[cfg(test)]
        repo_path,
    )?;
    let mut commit_seeds: Vec<ObjectHash> = Vec::new();

    // Resolve each want:
    // - Blob and tree wants (e.g. promisor lazy fetches) are spooled verbatim
    //   instead of being walked as commits, mirroring `RepoType::LibraRepo`.
    // - Annotated tags are peeled down to the commit they target (spooling each
    //   tag object along the way).
    // - Commits (and other wants) seed the commit graph walk.
    for spec in want {
        let Ok(oid) = libra_core::internal::object_format::parse_hex_for_kind(hash_kind, spec)
        else {
            continue;
        };
        match storage.get_object_type(&oid) {
            Ok(obj_type @ (ObjectType::Blob | ObjectType::Tree)) => {
                if seen.insert(oid) {
                    spool.push(oid, obj_type)?;
                }
            }
            Ok(ObjectType::Tag) => {
                let mut current = oid;
                for _ in 0..32 {
                    if !seen.insert(current) {
                        break;
                    }
                    let tag = Tag::from_bytes(&storage.get(&current)?, current)?;
                    let target = tag.object_hash;
                    spool.push(current, ObjectType::Tag)?;
                    match storage.get_object_type(&target) {
                        Ok(ObjectType::Tag) => current = target,
                        Ok(ObjectType::Commit) => {
                            commit_seeds.push(target);
                            break;
                        }
                        _ => break,
                    }
                }
            }
            _ => {
                commit_seeds.push(oid);
            }
        }
    }

    let source_shallow = load_git_repo_shallow(repo_path)?;
    let bypass_have_for_shallow = unshallow || (depth.is_some() && !client_shallow.is_empty());
    let walk_have_set = if bypass_have_for_shallow {
        HashSet::new()
    } else {
        have_set.clone()
    };
    let (included, distances, graphs) = walk_git_commits_for_depth(
        storage,
        &commit_seeds,
        &walk_have_set,
        depth,
        &source_shallow,
    )?;

    let exempt_commits: HashSet<ObjectHash> = commit_seeds.iter().copied().collect();
    let mut tree_roots: Vec<ObjectHash> = Vec::new();
    let mut included_oids: Vec<ObjectHash> = included.iter().copied().collect();
    included_oids.sort_by_key(ToString::to_string);
    for oid in &included_oids {
        if !seen.insert(*oid) {
            continue;
        }
        let graph = graphs.get(oid).ok_or_else(|| {
            GitError::CustomError(format!("internal walk missed included commit {oid}"))
        })?;
        tree_roots.push(graph.tree_id);
        if exempt_commits.contains(oid) || filter.is_none_or(|f| f.allows_commit()) {
            spool.push(*oid, ObjectType::Commit)?;
        }
    }

    let shallow = shallow_boundaries_for_depth(
        &included,
        &distances,
        &graphs,
        &walk_have_set,
        depth,
        &source_shallow,
    );
    let unshallow_out = compute_unshallow_boundaries(
        client_shallow,
        &shallow,
        &included,
        depth,
        unshallow,
        hash_kind,
    );
    drop(included_oids);
    drop(included);
    drop(distances);
    drop(graphs);

    // Every tree and blob reachable from the collected commits (filtered during
    // traversal so dropped objects are neither spooled nor decoded).
    match filter {
        None => {
            let mut tree_queue: VecDeque<ObjectHash> = tree_roots.into_iter().collect();
            while let Some(tree_oid) = tree_queue.pop_front() {
                if !seen.insert(tree_oid) {
                    continue;
                }
                let tree = Tree::from_bytes(&storage.get(&tree_oid)?, tree_oid)?;
                for item in &tree.tree_items {
                    match item.mode {
                        TreeItemMode::Tree => tree_queue.push_back(item.id),
                        // A gitlink points at a commit in another repository.
                        TreeItemMode::Commit => {}
                        _ => {
                            if seen.insert(item.id) {
                                spool.push(item.id, ObjectType::Blob)?;
                            }
                        }
                    }
                }
                spool.push(tree_oid, ObjectType::Tree)?;
            }
        }
        Some(active_filter) => {
            let walk_needed = active_filter.min_tree_depth_limit() != Some(0)
                && (active_filter.may_keep_tree_at_or_below(0)
                    || active_filter.may_keep_blob_at_or_below(1));
            if walk_needed {
                let track_paths = active_filter.has_sparse_oid();
                let needs_size = active_filter.needs_blob_size();
                let mut tree_queue: VecDeque<(ObjectHash, u32, String)> = tree_roots
                    .into_iter()
                    .map(|root| (root, 0, String::new()))
                    .collect();
                let mut best_depth: HashMap<(ObjectHash, String), u32> = HashMap::new();
                while let Some((tree_oid, depth, prefix)) = tree_queue.pop_front() {
                    let key_prefix = if track_paths {
                        prefix.clone()
                    } else {
                        String::new()
                    };
                    if best_depth
                        .get(&(tree_oid, key_prefix.clone()))
                        .is_some_and(|&prev| prev <= depth)
                    {
                        continue;
                    }
                    best_depth.insert((tree_oid, key_prefix), depth);

                    if active_filter.allows_tree_at_depth(depth) && seen.insert(tree_oid) {
                        spool.push(tree_oid, ObjectType::Tree)?;
                    }

                    let child_depth = depth.saturating_add(1);
                    if !active_filter.should_descend_to_depth(child_depth) {
                        continue;
                    }

                    let tree = Tree::from_bytes(&storage.get(&tree_oid)?, tree_oid)?;
                    for item in &tree.tree_items {
                        match item.mode {
                            TreeItemMode::Tree => {
                                let child_prefix = if track_paths {
                                    if prefix.is_empty() {
                                        item.name.clone()
                                    } else {
                                        format!("{prefix}/{}", item.name)
                                    }
                                } else {
                                    String::new()
                                };
                                tree_queue.push_back((item.id, child_depth, child_prefix));
                            }
                            // A gitlink points at a commit in another repository.
                            TreeItemMode::Commit => {}
                            _ => {
                                if seen.contains(&item.id) {
                                    continue;
                                }
                                let child_path = if track_paths {
                                    if prefix.is_empty() {
                                        item.name.clone()
                                    } else {
                                        format!("{prefix}/{}", item.name)
                                    }
                                } else {
                                    String::new()
                                };
                                if !active_filter.may_allow_blob_at(child_depth, &child_path) {
                                    continue;
                                }
                                let allowed = if needs_size {
                                    let blob_size = storage.get(&item.id)?.len() as u64;
                                    active_filter.allows_blob(child_depth, blob_size, &child_path)
                                } else {
                                    true
                                };
                                if allowed && seen.insert(item.id) {
                                    spool.push(item.id, ObjectType::Blob)?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // include-tag: like `git-upload-pack`, also send an annotated tag object
    // whose target commit is being sent, so the receiver can create
    // `refs/tags/<name>` for tags it auto-follows.
    if filter.is_none_or(|f| f.allows_tag()) {
        include_reachable_tags_to_spool(
            storage, repo_path, &have_set, &mut seen, &mut spool, hash_kind,
        )?;
    }

    let spool = spool.finish()?;
    Ok((spool, shallow, unshallow_out))
}

/// Decode one spooled object from `storage` into a pack [`Entry`].
fn decode_spooled_object(
    storage: &ClientStorage,
    oid: ObjectHash,
    obj_type: ObjectType,
) -> Result<Entry, IoError> {
    let data = storage
        .get(&oid)
        .map_err(|error| IoError::other(format!("failed to read object {oid}: {error}")))?;
    Ok(Entry {
        obj_type,
        data,
        hash: oid,
        chain_len: 0,
    })
}

/// Stream decoded entries from `spool` through a bounded channel into
/// `pack_writer::encode_pack_stream`, and frame the encoded chunks directly
/// onto a `FetchStream`.
fn stream_git_repo_spool_to_fetch_response(
    storage: ClientStorage,
    spool: OidSpool,
    shallow: Vec<String>,
    unshallow: Vec<String>,
    hash_kind: HashKind,
    #[cfg(test)] repo_path: &Path,
) -> Result<FetchStream, IoError> {
    let total_objects = spool.total_objects();
    let (entry_tx, entry_rx) =
        tokio::sync::mpsc::channel::<Result<Entry, IoError>>(GIT_REPO_STREAM_CHANNEL_CAPACITY);

    #[cfg(test)]
    let probe = test_support::active_residency_probe(repo_path);

    #[cfg(test)]
    let encoder_entry_rx = if let Some(probe) = probe.clone() {
        let (tap_tx, tap_rx) = tokio::sync::mpsc::channel::<Result<Entry, IoError>>(1);
        let mut upstream = entry_rx;
        tokio::spawn(async move {
            while let Some(item) = upstream.recv().await {
                let is_ok = item.is_ok();
                if tap_tx.send(item).await.is_err() {
                    if is_ok {
                        probe.on_entry_consumed();
                    }
                    break;
                }
                if is_ok {
                    probe.on_entry_consumed();
                }
            }
        });
        tap_rx
    } else {
        entry_rx
    };
    #[cfg(not(test))]
    let encoder_entry_rx = entry_rx;

    let pack_rx = libra_core::internal::pack_writer::encode_pack_stream(
        encoder_entry_rx,
        total_objects,
        hash_kind,
        0,
    );

    if total_objects == 0 {
        drop(spool);
        drop(entry_tx);
    } else {
        let mut reader = spool.open_reader()?;
        tokio::task::spawn_blocking(move || {
            let mut batch: Vec<(ObjectHash, ObjectType)> =
                Vec::with_capacity(GIT_REPO_DECODE_BATCH_SIZE);
            loop {
                let read = match reader.read_batch(GIT_REPO_DECODE_BATCH_SIZE, &mut batch) {
                    Ok(count) => count,
                    Err(error) => {
                        let _ = entry_tx.blocking_send(Err(error));
                        break;
                    }
                };
                if read == 0 {
                    break;
                }
                for (oid, obj_type) in batch.drain(..) {
                    match decode_spooled_object(&storage, oid, obj_type) {
                        Ok(entry) => {
                            #[cfg(test)]
                            if let Some(probe) = &probe {
                                probe.on_entry_decoded();
                            }
                            if entry_tx.blocking_send(Ok(entry)).is_err() {
                                #[cfg(test)]
                                if let Some(probe) = &probe {
                                    probe.on_entry_consumed();
                                }
                                return;
                            }
                        }
                        Err(error) => {
                            let _ = entry_tx.blocking_send(Err(error));
                            return;
                        }
                    }
                }
            }
            // `reader` drops here, closing and deleting the temporary OID spool file.
        });
    }

    Ok(frame_pack_stream_to_fetch_response(
        pack_rx, shallow, unshallow,
    ))
}

/// Graph facts needed after the shortest-distance walk.
struct WalkedCommit {
    parents: Vec<ObjectHash>,
    tree_id: ObjectHash,
}

type DepthWalkResult = (
    HashSet<ObjectHash>,
    HashMap<ObjectHash, usize>,
    HashMap<ObjectHash, WalkedCommit>,
);

/// Shortest distance from any want, truncated at `depth`.
fn load_git_repo_shallow(repo_path: &Path) -> Result<ShallowSet, GitError> {
    let hash_kind =
        git_repo_hash_kind(repo_path).map_err(|error| GitError::IOError(IoError::other(error)))?;
    ShallowSet::load_at_for_kind(&repo_path.join("shallow"), hash_kind).map_err(|error| {
        GitError::CustomError(format!("source shallow metadata is corrupt: {error}"))
    })
}

fn walk_git_commits_for_depth(
    storage: &ClientStorage,
    seeds: &[ObjectHash],
    have_set: &HashSet<String>,
    depth: Option<usize>,
    source_shallow: &ShallowSet,
) -> Result<DepthWalkResult, GitError> {
    let mut distances: HashMap<ObjectHash, usize> = HashMap::new();
    let mut graphs: HashMap<ObjectHash, WalkedCommit> = HashMap::new();
    let mut queue: VecDeque<(ObjectHash, usize)> = VecDeque::new();

    for oid in seeds {
        if have_set.contains(&oid.to_string()) {
            continue;
        }
        if depth.is_some_and(|max| max == 0) {
            continue;
        }
        distances.insert(*oid, 0);
        queue.push_back((*oid, 0));
    }

    while let Some((oid, distance)) = queue.pop_front() {
        if distances.get(&oid).is_some_and(|&known| known < distance) {
            continue;
        }
        if depth.is_some_and(|max| distance >= max) {
            distances.remove(&oid);
            continue;
        }
        let graph = match graphs.entry(oid) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let commit = Commit::from_bytes(&storage.get(&oid)?, oid)?;
                entry.insert(WalkedCommit {
                    parents: commit.parent_commit_ids.clone(),
                    tree_id: commit.tree_id,
                })
            }
        };
        if source_shallow.is_boundary(&oid) || depth.is_some_and(|max| distance + 1 >= max) {
            continue;
        }
        for parent in graph.parents.clone() {
            if have_set.contains(&parent.to_string()) {
                continue;
            }
            let next = distance + 1;
            if distances.get(&parent).is_none_or(|&known| next < known) {
                distances.insert(parent, next);
                queue.push_back((parent, next));
            }
        }
    }

    let included: HashSet<ObjectHash> = distances.keys().copied().collect();
    Ok((included, distances, graphs))
}

/// ADR-CL-02 boundary pass: missing parent, or a root exactly on the cutoff.
fn shallow_boundaries_for_depth(
    included: &HashSet<ObjectHash>,
    distances: &HashMap<ObjectHash, usize>,
    graphs: &HashMap<ObjectHash, WalkedCommit>,
    have_set: &HashSet<String>,
    depth: Option<usize>,
    source_shallow: &ShallowSet,
) -> Vec<String> {
    let mut shallow: Vec<String> = match depth {
        Some(max) => included
            .iter()
            .filter_map(|oid| {
                let graph = graphs.get(oid)?;
                let distance = *distances.get(oid)?;
                let missing_parent = graph.parents.iter().any(|parent| {
                    !included.contains(parent) && !have_set.contains(&parent.to_string())
                });
                let root_at_cutoff = graph.parents.is_empty() && distance + 1 == max;
                (missing_parent || root_at_cutoff).then_some(oid.to_string())
            })
            .collect(),
        None => Vec::new(),
    };
    for oid in source_shallow.oids() {
        if included.contains(oid) {
            shallow.push(oid.to_string());
        }
    }
    shallow.sort();
    shallow.dedup();
    shallow
}

/// Compute `unshallow <oid>` updates for client shallow boundaries that are no
/// longer shallow after a deepen (`--depth`) or `--unshallow` walk.
fn compute_unshallow_boundaries(
    client_shallow: &[String],
    new_shallow: &[String],
    included: &HashSet<ObjectHash>,
    depth: Option<usize>,
    unshallow: bool,
    hash_kind: HashKind,
) -> Vec<String> {
    if client_shallow.is_empty() || (!unshallow && depth.is_none()) {
        return Vec::new();
    }
    let new_shallow_set: HashSet<&str> = new_shallow.iter().map(String::as_str).collect();
    let mut out: Vec<String> = client_shallow
        .iter()
        .filter(|old| {
            !new_shallow_set.contains(old.as_str())
                && (unshallow
                    || libra_core::internal::object_format::parse_hex_for_kind(hash_kind, old)
                        .is_ok_and(|oid| included.contains(&oid)))
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Add annotated tag objects whose peeled target is in the just-sent set.
fn include_reachable_tags_to_spool(
    storage: &ClientStorage,
    repo_path: &Path,
    have_set: &HashSet<String>,
    seen: &mut HashSet<ObjectHash>,
    spool: &mut OidSpoolWriter,
    hash_kind: HashKind,
) -> Result<(), GitError> {
    let Ok(refs) = read_git_repo_refs(repo_path) else {
        return Ok(());
    };
    // `refs/tags/<name>` -> peeled target oid, for annotated tags only.
    let peeled: BTreeMap<String, String> = refs
        .iter()
        .filter_map(|r| {
            r._ref
                .strip_suffix("^{}")
                .map(|base| (base.to_string(), r._hash.clone()))
        })
        .collect();

    for r in &refs {
        if r._ref.ends_with("^{}") || !r._ref.starts_with("refs/tags/") {
            continue;
        }
        let Some(target) = peeled.get(&r._ref) else {
            continue; // lightweight tag: no tag object to send
        };
        let Ok(target_oid) =
            libra_core::internal::object_format::parse_hex_for_kind(hash_kind, target)
        else {
            continue;
        };
        let Ok(tag_oid) =
            libra_core::internal::object_format::parse_hex_for_kind(hash_kind, &r._hash)
        else {
            continue;
        };
        // Send only when the target was just packed (not merely already had) and
        // the tag object itself has not been sent yet.
        if !seen.contains(&target_oid) || have_set.contains(target) || seen.contains(&tag_oid) {
            continue;
        }
        if matches!(storage.get_object_type(&tag_oid), Ok(ObjectType::Tag)) {
            // Validate tag object parses cleanly before spooling.
            let _ = Tag::from_bytes(&storage.get(&tag_oid)?, tag_oid)?;
            seen.insert(tag_oid);
            spool.push(tag_oid, ObjectType::Tag)?;
        }
    }
    Ok(())
}

/// Build the pack entry for a blob or tree want, if `oid` is one.
///
/// A promisor lazy fetch asks for a single missing object, so those wants are
/// transferred as-is instead of being walked as commits.
fn direct_object_entry(oid: &ObjectHash) -> Option<Entry> {
    let storage = ClientStorage::try_init(libra_core::utils::path::objects()).ok()?;
    let object_type = storage.get_object_type(oid).ok()?;
    match object_type {
        ObjectType::Blob | ObjectType::Tree => {
            let data = storage.get(oid).ok()?;
            Some(Entry {
                obj_type: object_type,
                data,
                hash: *oid,
                chain_len: 0,
            })
        }
        _ => None,
    }
}

/// Apply `filter` to a pack's object list.
///
/// Explicitly wanted tip objects (`exempt_oids`: direct wants, wanted tags, and
/// wanted commit tips) remain exempt from filtering so refs stay valid, while
/// all reachable trees, blobs, and ancestor objects are evaluated against all
/// constituent filters (depth, size, object type, sparse rules, and `combine:`).
fn apply_object_filter(
    entries: Vec<Entry>,
    filter: ObjectFilter,
    exempt_oids: &HashSet<ObjectHash>,
) -> Vec<Entry> {
    let walk_needed = filter.min_tree_depth_limit() != Some(0)
        && (filter.may_keep_tree_at_or_below(0) || filter.may_keep_blob_at_or_below(1));

    let mut kept_trees: HashSet<ObjectHash> = HashSet::new();
    let mut kept_blobs: HashSet<ObjectHash> = HashSet::new();

    if walk_needed {
        let mut roots: Vec<ObjectHash> = Vec::new();
        let mut trees: HashMap<ObjectHash, Tree> = HashMap::new();
        let mut blob_sizes: HashMap<ObjectHash, u64> = HashMap::new();
        for entry in &entries {
            match entry.obj_type {
                ObjectType::Commit => {
                    if let Ok(commit) = Commit::from_bytes(&entry.data, entry.hash) {
                        roots.push(commit.tree_id);
                    }
                }
                ObjectType::Tree => {
                    if let Ok(tree) = Tree::from_bytes(&entry.data, entry.hash) {
                        trees.insert(entry.hash, tree);
                    }
                }
                ObjectType::Blob => {
                    blob_sizes.insert(entry.hash, entry.data.len() as u64);
                }
                _ => {}
            }
        }

        let track_paths = filter.has_sparse_oid();
        let mut queue: VecDeque<(ObjectHash, u32, String)> = roots
            .into_iter()
            .map(|root| (root, 0, String::new()))
            .collect();
        let mut best_depth: HashMap<(ObjectHash, String), u32> = HashMap::new();

        while let Some((tree_oid, depth, prefix)) = queue.pop_front() {
            let key_prefix = if track_paths {
                prefix.clone()
            } else {
                String::new()
            };
            if best_depth
                .get(&(tree_oid, key_prefix.clone()))
                .is_some_and(|&prev| prev <= depth)
            {
                continue;
            }
            best_depth.insert((tree_oid, key_prefix), depth);

            if filter.allows_tree_at_depth(depth) {
                kept_trees.insert(tree_oid);
            }

            let child_depth = depth.saturating_add(1);
            if !filter.should_descend_to_depth(child_depth) {
                continue;
            }

            let Some(tree) = trees.get(&tree_oid) else {
                continue;
            };
            for item in &tree.tree_items {
                match item.mode {
                    TreeItemMode::Tree => {
                        let child_prefix = if track_paths {
                            if prefix.is_empty() {
                                item.name.clone()
                            } else {
                                format!("{prefix}/{}", item.name)
                            }
                        } else {
                            String::new()
                        };
                        queue.push_back((item.id, child_depth, child_prefix));
                    }
                    TreeItemMode::Commit => {}
                    _ => {
                        let child_path = if track_paths {
                            if prefix.is_empty() {
                                item.name.clone()
                            } else {
                                format!("{prefix}/{}", item.name)
                            }
                        } else {
                            String::new()
                        };
                        if let Some(&size) = blob_sizes.get(&item.id)
                            && filter.allows_blob(child_depth, size, &child_path)
                        {
                            kept_blobs.insert(item.id);
                        }
                    }
                }
            }
        }
    }

    entries
        .into_iter()
        .filter(|entry| {
            if exempt_oids.contains(&entry.hash) {
                return true;
            }
            match entry.obj_type {
                ObjectType::Commit => filter.allows_commit(),
                ObjectType::Tag => filter.allows_tag(),
                ObjectType::Tree => kept_trees.contains(&entry.hash),
                ObjectType::Blob => kept_blobs.contains(&entry.hash),
                _ => true,
            }
        })
        .collect()
}

fn append_sideband_frame(out: &mut BytesMut, channel: u8, payload: &[u8]) {
    let pkt_len = payload.len() + 5; // 4-byte hex length + 1-byte sideband channel + payload
    let len_hex = format!("{pkt_len:04x}");
    out.extend_from_slice(len_hex.as_bytes());
    out.extend_from_slice(&[channel]);
    out.extend_from_slice(payload);
}

fn build_response_preamble(shallow: &[String], unshallow: &[String]) -> Bytes {
    let mut preamble = BytesMut::new();
    // Shallow boundary section: `shallow <oid>` / `unshallow <oid>` pkt-lines,
    // then a flush, before the NAK — so the receiver can persist the shallow metadata.
    if !shallow.is_empty() || !unshallow.is_empty() {
        for oid in shallow {
            let line = format!("shallow {oid}\n");
            let len_hex = format!("{:04x}", line.len() + 4);
            preamble.extend_from_slice(len_hex.as_bytes());
            preamble.extend_from_slice(line.as_bytes());
        }
        for oid in unshallow {
            let line = format!("unshallow {oid}\n");
            let len_hex = format!("{:04x}", line.len() + 4);
            preamble.extend_from_slice(len_hex.as_bytes());
            preamble.extend_from_slice(line.as_bytes());
        }
        preamble.extend_from_slice(b"0000");
    }
    let nak_line = "NAK\n";
    let nak_len_hex = format!("{:04x}", nak_line.len() + 4);
    preamble.extend_from_slice(nak_len_hex.as_bytes());
    preamble.extend_from_slice(nak_line.as_bytes());
    preamble.freeze()
}

struct PackResponseStreamState {
    preamble: Option<Bytes>,
    pack_rx: tokio::sync::mpsc::Receiver<Result<Bytes, IoError>>,
    current_chunk: Bytes,
    current_offset: usize,
    pending: Vec<u8>,
    header_magic: [u8; 4],
    total_pack_bytes: u64,
    finished: bool,
}

/// Frame a streaming pack byte channel into upload-pack pkt-line / sideband-1
/// chunks (≤ 65 500 B each) yielded directly onto `FetchStream` without
/// materializing full `pack_data` or `response_data` buffers.
fn frame_pack_stream_to_fetch_response(
    pack_rx: tokio::sync::mpsc::Receiver<Result<Bytes, IoError>>,
    shallow: Vec<String>,
    unshallow: Vec<String>,
) -> FetchStream {
    let state = PackResponseStreamState {
        preamble: Some(build_response_preamble(&shallow, &unshallow)),
        pack_rx,
        current_chunk: Bytes::new(),
        current_offset: 0,
        pending: Vec::with_capacity(SIDEBAND_CHUNK_SIZE),
        header_magic: [0_u8; 4],
        total_pack_bytes: 0,
        finished: false,
    };

    let response_stream = stream::unfold(state, |mut state| async move {
        if let Some(preamble) = state.preamble.take() {
            return Some((Ok(preamble), state));
        }
        if state.finished {
            return None;
        }

        loop {
            if state.current_offset < state.current_chunk.len() {
                let remaining = &state.current_chunk[state.current_offset..];
                let space = SIDEBAND_CHUNK_SIZE - state.pending.len();
                let take = remaining.len().min(space);
                let slice = &remaining[..take];

                if state.total_pack_bytes < 4 {
                    let already = state.total_pack_bytes as usize;
                    let copy_len = (4 - already).min(slice.len());
                    state.header_magic[already..already + copy_len]
                        .copy_from_slice(&slice[..copy_len]);
                }
                state.total_pack_bytes += slice.len() as u64;
                state.pending.extend_from_slice(slice);
                state.current_offset += take;

                if state.total_pack_bytes >= 4 && &state.header_magic != b"PACK" {
                    state.finished = true;
                    return Some((Err(IoError::other("Invalid pack signature")), state));
                }

                if state.pending.len() == SIDEBAND_CHUNK_SIZE {
                    let mut frame = BytesMut::with_capacity(SIDEBAND_CHUNK_SIZE + 5);
                    append_sideband_frame(&mut frame, 1, &state.pending);
                    state.pending.clear();
                    return Some((Ok(frame.freeze()), state));
                }
                continue;
            }

            match state.pack_rx.recv().await {
                Some(Ok(bytes)) => {
                    if !bytes.is_empty() {
                        state.current_chunk = bytes;
                        state.current_offset = 0;
                    }
                }
                Some(Err(error)) => {
                    state.finished = true;
                    return Some((Err(error), state));
                }
                None => {
                    state.finished = true;
                    if state.total_pack_bytes < 12 || &state.header_magic != b"PACK" {
                        return Some((Err(IoError::other("Invalid pack signature")), state));
                    }
                    let mut final_frame = BytesMut::with_capacity(state.pending.len() + 9);
                    if !state.pending.is_empty() {
                        append_sideband_frame(&mut final_frame, 1, &state.pending);
                        state.pending.clear();
                    }
                    final_frame.extend_from_slice(b"0000");
                    return Some((Ok(final_frame.freeze()), state));
                }
            }
        }
    });

    Box::pin(response_stream) as FetchStream
}

async fn encode_entries_to_fetch_response(
    entries: Vec<Entry>,
    shallow: Vec<String>,
    unshallow: Vec<String>,
    hash_kind: HashKind,
) -> Result<FetchStream, IoError> {
    // ADR-CLH-01 / ADR-IG-01 / IG-05: reuse the single streaming pack encoder
    // and frame chunks directly into `FetchStream` without materializing whole
    // `pack_data` or `response_data` vectors.
    let total_objects = entries.len();
    let (entry_tx, entry_rx) =
        tokio::sync::mpsc::channel::<Result<Entry, IoError>>(GIT_REPO_STREAM_CHANNEL_CAPACITY);
    let pack_rx = libra_core::internal::pack_writer::encode_pack_stream(
        entry_rx,
        total_objects,
        hash_kind,
        0,
    );

    tokio::spawn(async move {
        for entry in entries {
            if entry_tx.send(Ok(entry)).await.is_err() {
                break;
            }
        }
    });

    Ok(frame_pack_stream_to_fetch_response(
        pack_rx, shallow, unshallow,
    ))
}

fn tag_object_hash(object: &tag::TagObject) -> String {
    match object {
        tag::TagObject::Commit(commit) => commit.id.to_string(),
        tag::TagObject::Tag(tag) => tag.id.to_string(),
        tag::TagObject::Tree(tree) => tree.id.to_string(),
        tag::TagObject::Blob(blob) => blob.id.to_string(),
    }
}

async fn tag_refs(tag: tag::Tag) -> Result<Vec<DiscRef>, GitError> {
    let refname = format!("refs/tags/{}", tag.name);
    let mut refs = vec![DiscRef {
        _hash: tag_object_hash(&tag.object),
        _ref: refname.clone(),
    }];

    if let tag::TagObject::Tag(tag_object) = tag.object {
        refs.push(DiscRef {
            _hash: peel_tag_object_hash(tag_object.object_hash, &refname).await?,
            _ref: format!("{refname}^{{}}"),
        });
    }

    Ok(refs)
}

async fn peel_tag_object_hash(
    mut object_hash: git_internal::hash::ObjectHash,
    refname: &str,
) -> Result<String, GitError> {
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(object_hash) {
            return Err(GitError::CustomError(format!(
                "detected cycle while peeling tag '{refname}'"
            )));
        }

        match tag::load_object_trait(&object_hash).await? {
            tag::TagObject::Commit(commit) => return Ok(commit.id.to_string()),
            tag::TagObject::Tree(tree) => return Ok(tree.id.to_string()),
            tag::TagObject::Blob(blob) => return Ok(blob.id.to_string()),
            tag::TagObject::Tag(tag) => object_hash = tag.object_hash,
        }
    }
}

/// Server/local partial-clone filter policy loaded from `uploadpack.allowfilter`
/// and `uploadpackfilter.*` configuration keys.
#[doc(hidden)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadPackFilterPolicy {
    pub(crate) allow_filter: Option<bool>,
    pub(crate) default_allow: Option<bool>,
    pub(crate) allow_blob_none: Option<bool>,
    pub(crate) allow_blob_limit: Option<bool>,
    pub(crate) allow_tree: Option<bool>,
    pub(crate) allow_object_type: Option<bool>,
    pub(crate) allow_sparse_oid: Option<bool>,
    pub(crate) allow_combine: Option<bool>,
    pub(crate) tree_max_depth: Option<u64>,
    pub(crate) has_any_policy_key: bool,
}

impl UploadPackFilterPolicy {
    /// Parse policy entries in precedence order (later entries override earlier
    /// ones; section, canonical subsection names, and variable names are matched
    /// case-insensitively).
    #[doc(hidden)]
    pub fn from_entries<'a>(
        entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, String> {
        let mut policy = Self::default();
        for (key, value) in entries {
            let normalized_key = key.trim().to_ascii_lowercase();
            match normalized_key.as_str() {
                "uploadpack.allowfilter" => {
                    let parsed = libra_core::internal::config::parse_git_config_bool(value)
                        .ok_or_else(|| format!("bad boolean config value '{value}' for '{key}'"))?;
                    policy.allow_filter = Some(parsed);
                }
                "uploadpackfilter.allow" => {
                    policy.has_any_policy_key = true;
                    policy.default_allow = Some(
                        libra_core::internal::config::parse_git_config_bool(value).ok_or_else(
                            || format!("bad boolean config value '{value}' for '{key}'"),
                        )?,
                    );
                }
                "uploadpackfilter.blob:none.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_blob_none = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.blob:limit.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_blob_limit = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.tree.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_tree = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.object:type.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_object_type = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.sparse:oid.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_sparse_oid = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.combine.allow" => {
                    policy.has_any_policy_key = true;
                    policy.allow_combine = Some(parse_policy_bool(key, value)?);
                }
                "uploadpackfilter.tree.maxdepth" => {
                    policy.has_any_policy_key = true;
                    if libra_core::internal::config::is_valueless_config_raw(value) {
                        return Err(format!("missing numeric value for '{key}'"));
                    }
                    let normalized = value.trim().to_ascii_lowercase();
                    let parsed = libra_core::internal::config::parse_git_config_int(&normalized)
                        .ok_or_else(|| format!("bad numeric config value '{value}' for '{key}'"))?;
                    let depth = u64::try_from(parsed)
                        .map_err(|_| format!("invalid negative value '{value}' for '{key}'"))?;
                    policy.tree_max_depth = Some(depth);
                }
                _ => {}
            }
        }
        Ok(policy)
    }

    #[doc(hidden)]
    pub fn is_server_filtering_enabled(&self) -> bool {
        self.allow_filter == Some(true)
    }

    pub(crate) fn should_enforce_local_filter(&self) -> bool {
        self.allow_filter.is_some() || self.has_any_policy_key
    }

    fn is_type_allowed(&self, per_type: Option<bool>) -> bool {
        per_type.or(self.default_allow).unwrap_or(true)
    }

    /// Validate a filter request against `upload-pack` protocol policy (`uploadpack.allowfilter`
    /// must be `true`, and `uploadpackfilter.*` rules are enforced).
    #[doc(hidden)]
    pub fn validate_server_filter(
        &self,
        filter: &ObjectFilter,
        raw_spec: Option<&str>,
    ) -> Result<(), String> {
        if !self.is_server_filtering_enabled() {
            let spec = raw_spec
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| filter.config_value());
            return Err(format!(
                "filtering capability not negotiated: filter '{spec}' not allowed"
            ));
        }
        self.validate_policy_rules(filter, raw_spec)
    }

    /// Validate a filter request for direct `LocalClient` filesystem transfers.
    /// When neither `uploadpack.allowfilter` nor any `uploadpackfilter.*` key is configured,
    /// direct local `--filter` remains permissive for partial-clone compatibility.
    pub(crate) fn validate_local_filter(
        &self,
        filter: &ObjectFilter,
        raw_spec: Option<&str>,
    ) -> Result<(), String> {
        if !self.should_enforce_local_filter() {
            return Ok(());
        }
        if self.allow_filter == Some(false) {
            let spec = raw_spec
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| filter.config_value());
            return Err(format!(
                "filter '{spec}' not allowed: uploadpack.allowfilter is false"
            ));
        }
        self.validate_policy_rules(filter, raw_spec)
    }

    fn validate_policy_rules(
        &self,
        filter: &ObjectFilter,
        raw_spec: Option<&str>,
    ) -> Result<(), String> {
        if let Some(raw) = raw_spec.map(str::trim)
            && raw.starts_with("combine:")
            && !matches!(filter, ObjectFilter::Combine(_))
            && !self.is_type_allowed(self.allow_combine)
        {
            return Err(format!("filter '{raw}' not allowed"));
        }
        self.validate_filter_node(filter)
    }

    fn validate_filter_node(&self, filter: &ObjectFilter) -> Result<(), String> {
        let allowed = match filter {
            ObjectFilter::BlobNone => self.is_type_allowed(self.allow_blob_none),
            ObjectFilter::BlobLimit(_) => self.is_type_allowed(self.allow_blob_limit),
            ObjectFilter::TreeDepth(depth) => {
                if !self.is_type_allowed(self.allow_tree) {
                    return Err(format!("filter '{}' not allowed", filter.config_value()));
                }
                if let Some(max_depth) = self.tree_max_depth
                    && u64::from(*depth) > max_depth
                {
                    return Err(format!(
                        "filter '{}' not allowed: tree depth {} exceeds maxDepth {}",
                        filter.config_value(),
                        depth,
                        max_depth
                    ));
                }
                return Ok(());
            }
            ObjectFilter::ObjectType(_) => self.is_type_allowed(self.allow_object_type),
            ObjectFilter::SparseOid { .. } => self.is_type_allowed(self.allow_sparse_oid),
            ObjectFilter::Combine(parts) => {
                if !self.is_type_allowed(self.allow_combine) {
                    return Err(format!("filter '{}' not allowed", filter.config_value()));
                }
                for part in parts {
                    self.validate_filter_node(part)?;
                }
                return Ok(());
            }
        };
        if !allowed {
            return Err(format!("filter '{}' not allowed", filter.config_value()));
        }
        Ok(())
    }
}

fn parse_policy_bool(key: &str, value: &str) -> Result<bool, String> {
    libra_core::internal::config::parse_git_config_bool(value)
        .ok_or_else(|| format!("bad boolean config value '{value}' for '{key}'"))
}

#[cfg(test)]
fn parse_git_ini_section(inner: &str) -> String {
    let inner = inner.trim();
    let mut quote = false;
    let mut escaped = false;
    let mut split_at = None;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote {
            match ch {
                '\\' => escaped = true,
                '"' => quote = false,
                _ => {}
            }
            continue;
        }
        if ch == '"' {
            quote = true;
        } else if ch.is_ascii_whitespace() {
            split_at = Some(idx);
            break;
        }
    }
    if let Some(idx) = split_at {
        let head = inner[..idx].trim().to_ascii_lowercase();
        let rest = inner[idx..].trim();
        let sub = if let Some(stripped) = rest.strip_prefix('"') {
            parse_git_ini_quoted(stripped)
        } else {
            rest.to_string()
        };
        if sub.is_empty() {
            head
        } else {
            format!("{head}.{sub}")
        }
    } else if let Some((head, tail)) = inner.split_once('.') {
        format!("{}.{}", head.to_ascii_lowercase(), tail)
    } else {
        inner.to_ascii_lowercase()
    }
}

#[cfg(test)]
fn parse_git_ini_quoted(after_open_quote: &str) -> String {
    let mut out = String::new();
    let mut escaped = false;
    for ch in after_open_quote.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
fn strip_git_ini_comment_and_parse_value(raw: &str) -> String {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in raw.trim().chars() {
        if escaped {
            let resolved = match ch {
                'n' => '\n',
                't' => '\t',
                'b' => '\u{8}',
                other => other,
            };
            out.push(resolved);
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                other => out.push(other),
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => in_quotes = true,
            '#' | ';' => break,
            other => out.push(other),
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
fn split_git_ini_section_end(trimmed: &str) -> Option<(&str, &str)> {
    let rest = trimmed.strip_prefix('[')?;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        if ch == '"' {
            in_quotes = true;
        } else if ch == ']' {
            return Some((&rest[..idx], rest[idx + 1..].trim()));
        }
    }
    None
}

#[cfg(test)]
fn strip_git_ini_comment_outside_quotes(line: &str) -> &str {
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && (ch == '#' || ch == ';') {
            return &line[..idx];
        }
    }
    line
}

#[cfg(test)]
pub(crate) fn parse_git_config_entries_for_policy(text: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut logical_lines = Vec::new();
    let mut pending = String::new();
    for raw in text.lines() {
        let no_cr = raw.trim_end_matches('\r');
        let trailing_bs = no_cr.chars().rev().take_while(|&c| c == '\\').count();
        if trailing_bs % 2 == 1 {
            pending.push_str(&no_cr[..no_cr.len() - 1]);
            continue;
        }
        if pending.is_empty() {
            logical_lines.push(no_cr.to_string());
        } else {
            pending.push_str(no_cr.trim_start());
            logical_lines.push(std::mem::take(&mut pending));
        }
    }
    if !pending.is_empty() {
        logical_lines.push(pending);
    }

    let mut section = String::new();
    for raw in logical_lines {
        let mut remainder = raw.trim();
        if remainder.is_empty() || remainder.starts_with('#') || remainder.starts_with(';') {
            continue;
        }
        if remainder.starts_with('[') {
            let Some((inner, after_bracket)) = split_git_ini_section_end(remainder) else {
                continue;
            };
            section = parse_git_ini_section(inner);
            remainder = after_bracket;
            if remainder.is_empty() || remainder.starts_with('#') || remainder.starts_with(';') {
                continue;
            }
        }
        if section.is_empty() {
            continue;
        }
        let clean = strip_git_ini_comment_outside_quotes(remainder).trim();
        if clean.is_empty() {
            continue;
        }
        let (name, value) = match clean.split_once('=') {
            Some((name, value)) => (name.trim(), strip_git_ini_comment_and_parse_value(value)),
            None => (
                clean,
                libra_core::internal::config::VALUELESS_CONFIG_SENTINEL.to_string(),
            ),
        };
        if name.is_empty() {
            continue;
        }
        entries.push((format!("{}.{}", section, name.to_ascii_lowercase()), value));
    }
    entries
}

fn read_git_head_branch_for_include(repo_path: &Path) -> (Option<String>, Option<String>) {
    let head_path = repo_path.join("HEAD");
    let file = match fs::File::open(&head_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (None, None),
        Err(err) => {
            return (
                None,
                Some(format!(
                    "cannot open git HEAD '{}': {err}",
                    head_path.display()
                )),
            );
        }
    };
    let mut raw = Vec::new();
    if let Err(err) = file.take(4096).read_to_end(&mut raw) {
        return (
            None,
            Some(format!(
                "cannot read git HEAD '{}': {err}",
                head_path.display()
            )),
        );
    }
    let Ok(text) = std::str::from_utf8(&raw) else {
        return (
            None,
            Some(format!(
                "git HEAD '{}' is not valid UTF-8",
                head_path.display()
            )),
        );
    };
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if let Some(target) = trimmed.strip_prefix("ref:") {
        let target = target.trim();
        if let Some(branch) = target.strip_prefix("refs/heads/") {
            return (Some(branch.to_string()), None);
        }
    }
    (None, None)
}

pub(crate) fn load_git_upload_pack_filter_policy(
    repo_path: &Path,
) -> Result<UploadPackFilterPolicy, String> {
    let config_path = repo_path.join("config");
    let (branch, branch_error) = read_git_head_branch_for_include(repo_path);
    let ctx = libra_core::internal::config::ConfigIncludeContext {
        branch,
        branch_error,
        git_dir: Some(repo_path.to_path_buf()),
    };
    let entries = libra_core::internal::config::load_git_config_file_with_includes_bounded(
        &config_path,
        &ctx,
        MAX_GIT_CONFIG_POLICY_BYTES,
        true,
    )
    .map_err(|err| format!("{err:#}"))?;
    let pairs: Vec<(String, String)> = entries
        .into_iter()
        .map(|entry| {
            let kv = entry.to_config_kv_entry();
            (kv.key, kv.value)
        })
        .collect();
    UploadPackFilterPolicy::from_entries(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

#[doc(hidden)]
pub async fn load_libra_upload_pack_filter_policy(
    storage_dir: &Path,
    backend: libra_core::storage::StorageBackendKind,
    include_cli_overrides: bool,
) -> Result<UploadPackFilterPolicy, String> {
    let db_entries = match backend {
        libra_core::storage::StorageBackendKind::Redb => {
            let store = libra_core::storage::runtime::open_repo_config_store_read_only(storage_dir)
                .await
                .map_err(|err| {
                    format!(
                        "failed to open target config store '{}': {err}",
                        storage_dir.display()
                    )
                })?;
            ConfigKv::list_all_with_store(&*store)
                .await
                .map_err(|err| format!("failed to read target config entries: {err}"))?
        }
        libra_core::storage::StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(DATABASE);
            let conn = get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| {
                    format!(
                        "failed to open target database '{}': {err}",
                        db_path.display()
                    )
                })?;
            ConfigKv::list_all_with_conn(&conn)
                .await
                .map_err(|err| format!("failed to read target config entries: {err}"))?
        }
    };

    let mut pairs: Vec<(String, String)> = db_entries
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect();
    if include_cli_overrides
        && let Some(overrides) = libra_core::internal::config::current_cli_config_overrides()
    {
        for entry in overrides.entries() {
            pairs.push((entry.raw_key.clone(), entry.value.clone()));
        }
    }
    UploadPackFilterPolicy::from_entries(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum SparseFilterResolveError {
    MissingOrUnreadable { filter: String },
    Invalid { filter: String },
}

enum SparsePathLookupError {
    Missing,
    NotABlob,
}

fn find_blob_in_commit(
    storage: &ClientStorage,
    commit_oid: &ObjectHash,
    path: &str,
) -> Result<ObjectHash, SparsePathLookupError> {
    let commit_bytes = storage
        .get(commit_oid)
        .map_err(|_| SparsePathLookupError::Missing)?;
    let commit = Commit::from_bytes(&commit_bytes, *commit_oid)
        .map_err(|_| SparsePathLookupError::NotABlob)?;
    let mut current = commit.tree_id;
    let components: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    if components.is_empty() {
        return Err(SparsePathLookupError::NotABlob);
    }
    for (idx, component) in components.iter().enumerate() {
        let tree_bytes = storage
            .get(&current)
            .map_err(|_| SparsePathLookupError::Missing)?;
        let tree =
            Tree::from_bytes(&tree_bytes, current).map_err(|_| SparsePathLookupError::Missing)?;
        let entry = tree
            .tree_items
            .iter()
            .find(|item| item.name == *component)
            .ok_or(SparsePathLookupError::Missing)?;
        let is_last = idx + 1 == components.len();
        if is_last {
            if matches!(entry.mode, TreeItemMode::Tree | TreeItemMode::Commit) {
                return Err(SparsePathLookupError::NotABlob);
            }
            return Ok(entry.id);
        }
        if !matches!(entry.mode, TreeItemMode::Tree) {
            return Err(SparsePathLookupError::Missing);
        }
        current = entry.id;
    }
    Err(SparsePathLookupError::Missing)
}

fn peel_storage_object_to_commit(
    storage: &ClientStorage,
    mut oid: ObjectHash,
) -> Option<ObjectHash> {
    for _ in 0..32 {
        match storage.get_object_type(&oid).ok()? {
            ObjectType::Commit => return Some(oid),
            ObjectType::Tag => {
                let bytes = storage.get(&oid).ok()?;
                let tag = Tag::from_bytes(&bytes, oid).ok()?;
                oid = tag.object_hash;
            }
            _ => return None,
        }
    }
    None
}

fn resolve_sparse_rev_oid(
    refs: &[(String, String)],
    hash_kind: HashKind,
    rev: &str,
) -> Option<ObjectHash> {
    if let Some(oid) = refs
        .iter()
        .find(|(_, refname)| {
            refname == rev
                || refname == &format!("refs/heads/{rev}")
                || refname == &format!("refs/tags/{rev}")
        })
        .and_then(|(hash, _)| {
            libra_core::internal::object_format::parse_hex_for_kind(hash_kind, hash).ok()
        })
    {
        return Some(oid);
    }
    libra_core::internal::object_format::parse_hex_for_kind(hash_kind, rev).ok()
}

#[doc(hidden)]
pub fn resolve_sparse_filter_rules(
    storage: &ClientStorage,
    hash_kind: HashKind,
    refs: &[(String, String)],
    spec: &str,
    allowed_oids: Option<&HashSet<ObjectHash>>,
) -> Result<Vec<String>, SparseFilterResolveError> {
    let blob_oid = if let Some((rev, path)) = spec.split_once(':') {
        if path.is_empty() {
            return Err(SparseFilterResolveError::Invalid {
                filter: spec.to_string(),
            });
        }
        let rev_oid = resolve_sparse_rev_oid(refs, hash_kind, rev).ok_or_else(|| {
            SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            }
        })?;
        if let Some(allowed) = allowed_oids
            && !allowed.contains(&rev_oid)
        {
            return Err(SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            });
        }
        let commit_oid = peel_storage_object_to_commit(storage, rev_oid).ok_or_else(|| {
            SparseFilterResolveError::Invalid {
                filter: spec.to_string(),
            }
        })?;
        match find_blob_in_commit(storage, &commit_oid, path) {
            Ok(oid) => oid,
            Err(SparsePathLookupError::Missing) => {
                return Err(SparseFilterResolveError::MissingOrUnreadable {
                    filter: spec.to_string(),
                });
            }
            Err(SparsePathLookupError::NotABlob) => {
                return Err(SparseFilterResolveError::Invalid {
                    filter: spec.to_string(),
                });
            }
        }
    } else {
        let oid = resolve_sparse_rev_oid(refs, hash_kind, spec).ok_or_else(|| {
            SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            }
        })?;
        if let Some(allowed) = allowed_oids
            && !allowed.contains(&oid)
        {
            return Err(SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            });
        }
        let obj_type = storage.get_object_type(&oid).map_err(|_| {
            SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            }
        })?;
        if obj_type != ObjectType::Blob {
            return Err(SparseFilterResolveError::Invalid {
                filter: spec.to_string(),
            });
        }
        oid
    };

    let bytes =
        storage
            .get(&blob_oid)
            .map_err(|_| SparseFilterResolveError::MissingOrUnreadable {
                filter: spec.to_string(),
            })?;
    let text = String::from_utf8_lossy(&bytes);
    if text.contains('\0') {
        return Err(SparseFilterResolveError::Invalid {
            filter: spec.to_string(),
        });
    }
    let rules = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect::<Vec<_>>();
    if rules.is_empty() {
        return Err(SparseFilterResolveError::Invalid {
            filter: spec.to_string(),
        });
    }
    Ok(rules)
}

#[doc(hidden)]
pub fn populate_sparse_filter_rules_with_storage(
    filter: &mut ObjectFilter,
    storage: &ClientStorage,
    hash_kind: HashKind,
    refs: &[(String, String)],
    allowed_oids: Option<&HashSet<ObjectHash>>,
) -> Result<(), SparseFilterResolveError> {
    match filter {
        ObjectFilter::SparseOid { spec, rules } => {
            *rules = resolve_sparse_filter_rules(storage, hash_kind, refs, spec, allowed_oids)?;
            Ok(())
        }
        ObjectFilter::Combine(parts) => {
            for part in parts {
                populate_sparse_filter_rules_with_storage(
                    part,
                    storage,
                    hash_kind,
                    refs,
                    allowed_oids,
                )?;
            }
            Ok(())
        }
        ObjectFilter::BlobNone
        | ObjectFilter::BlobLimit(_)
        | ObjectFilter::TreeDepth(_)
        | ObjectFilter::ObjectType(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsStr, fs, future::pending, process::Command as StdCommand, sync::mpsc as std_mpsc,
        thread,
    };

    use libra_core::utils::test::{ChangeDirGuard, cwd_lock_guard, setup_with_new_libra_in};
    use serial_test::serial;
    use tempfile::tempdir;
    use tokio::{
        io::AsyncReadExt,
        sync::{mpsc, oneshot},
        time::{Duration, timeout},
    };
    use tokio_util::io::StreamReader;

    use super::*;
    use crate::git_protocol::ServiceType;

    struct DedicatedCwdLockHolder {
        release_tx: Option<std_mpsc::Sender<()>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl DedicatedCwdLockHolder {
        fn acquire() -> Self {
            let (ready_tx, ready_rx) = std_mpsc::channel();
            let (release_tx, release_rx) = std_mpsc::channel();
            let handle = thread::spawn(move || {
                let _cwd_lock = cwd_lock_guard();
                let _ = ready_tx.send(());
                let _ = release_rx.recv();
            });

            ready_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("dedicated thread should acquire the test cwd lock");

            Self {
                release_tx: Some(release_tx),
                handle: Some(handle),
            }
        }

        fn release(&mut self) {
            if let Some(release_tx) = self.release_tx.take() {
                let _ = release_tx.send(());
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for DedicatedCwdLockHolder {
        fn drop(&mut self) {
            self.release();
        }
    }

    fn run_git<I, S>(cwd: Option<&Path>, args: I) -> StdCommand
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = StdCommand::new("git");
        if let Some(path) = cwd {
            cmd.current_dir(path);
        }
        cmd.args(args);
        cmd
    }

    #[tokio::test]
    async fn discovery_reference_empty_repo_returns_refs() {
        let dir = tempdir().unwrap();
        let repo_path = dir.path().join("empty.git");
        run_git(None, ["init", "--bare", repo_path.to_str().unwrap()])
            .status()
            .unwrap();

        let client = LocalClient::from_path(&repo_path).unwrap();
        let refs = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();
        assert!(refs.refs.is_empty());
    }

    #[tokio::test]
    async fn git_repo_discovery_lists_branch_and_head_in_process() {
        // A non-bare Git repo with one commit: in-process discovery must list the
        // branch ref and a matching HEAD without spawning git-upload-pack.
        let dir = tempdir().unwrap();
        let repo = dir.path().join("work");
        assert!(
            run_git(None, ["init", repo.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        for (k, v) in [
            ("user.name", "Local Tester"),
            ("user.email", "local@test"),
            ("commit.gpgsign", "false"),
        ] {
            run_git(Some(&repo), ["config", k, v]).status().unwrap();
        }
        std::fs::write(repo.join("a.txt"), "content").unwrap();
        run_git(Some(&repo), ["add", "a.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c1"])
                .status()
                .unwrap()
                .success()
        );
        let head = String::from_utf8(
            run_git(Some(&repo), ["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        assert!(
            run_git(
                Some(&repo),
                ["update-ref", "refs/remotes/origin/main", "HEAD"],
            )
            .status()
            .unwrap()
            .success()
        );
        assert!(
            run_git(
                Some(&repo),
                [
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ],
            )
            .status()
            .unwrap()
            .success()
        );

        let client = LocalClient::from_path(&repo).unwrap();
        let result = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();

        // A branch ref pointing at HEAD's commit, plus a HEAD entry with the same oid.
        assert!(
            result
                .refs
                .iter()
                .any(|r| r._ref.starts_with("refs/heads/") && r._hash == head),
            "discovery should list the branch ref at {head}: {:?}",
            result
                .refs
                .iter()
                .map(|r| r._ref.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            result
                .refs
                .iter()
                .any(|r| r._ref == reflog::HEAD && r._hash == head),
            "discovery should list HEAD at {head}"
        );
        assert_eq!(
            result.refs.first().map(|reference| reference._ref.as_str()),
            Some(reflog::HEAD),
            "foreign Git advertisement must put HEAD before sorted refs: {:?}",
            result.refs
        );
        assert_eq!(
            result
                .refs
                .iter()
                .find(|reference| reference._ref == "refs/remotes/origin/HEAD")
                .map(|reference| reference._hash.as_str()),
            Some(head.as_str()),
            "a loose remote HEAD symref must advertise its resolved OID: {:?}",
            result.refs
        );
        // HEAD's symref target is advertised so `ls-remote --symref` keeps working.
        assert!(
            result
                .capabilities
                .iter()
                .any(|cap| cap.starts_with("symref=HEAD:refs/heads/")),
            "discovery should advertise the HEAD symref: {:?}",
            result.capabilities
        );
    }

    #[tokio::test]
    async fn git_repo_discovery_resolves_remote_head_symref() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("work");
        assert!(
            run_git(
                None,
                ["init", "--initial-branch=main", repo.to_str().unwrap()]
            )
            .status()
            .unwrap()
            .success()
        );
        for (key, value) in [
            ("user.name", "Local Tester"),
            ("user.email", "local@test"),
            ("commit.gpgsign", "false"),
        ] {
            assert!(
                run_git(Some(&repo), ["config", key, value])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(repo.join("a.txt"), "content").unwrap();
        assert!(
            run_git(Some(&repo), ["add", "a.txt"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c1"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(
                Some(&repo),
                ["update-ref", "refs/remotes/origin/main", "HEAD"]
            )
            .status()
            .unwrap()
            .success()
        );
        assert!(
            run_git(
                Some(&repo),
                [
                    "symbolic-ref",
                    "refs/remotes/origin/HEAD",
                    "refs/remotes/origin/main",
                ]
            )
            .status()
            .unwrap()
            .success()
        );
        let head = String::from_utf8(
            run_git(Some(&repo), ["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let client = LocalClient::from_path(&repo).unwrap();
        let result = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();
        assert!(
            result.refs.iter().any(|reference| {
                reference._ref == "refs/remotes/origin/HEAD" && reference._hash == head
            }),
            "remote HEAD must resolve to the target OID: {:?}",
            result.refs
        );
        assert!(
            !result.capabilities.iter().any(|capability| {
                capability == "symref=refs/remotes/origin/HEAD:refs/remotes/origin/main"
            }),
            "protocol v0 must not advertise a non-HEAD symref capability: {:?}",
            result.capabilities
        );

        let remote_head = repo.join(".git/refs/remotes/origin/HEAD");
        std::fs::write(&remote_head, "ref: refs/remotes/origin/HEAD\n").unwrap();
        let cycled = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();
        assert!(
            !cycled
                .refs
                .iter()
                .any(|reference| reference._ref == "refs/remotes/origin/HEAD"),
            "a cyclic symref must not advertise its literal contents as an OID: {:?}",
            cycled.refs
        );
    }

    #[tokio::test]
    async fn git_repo_discovery_advertises_peeled_annotated_tag() {
        // An annotated tag must be advertised with its `refs/tags/<n>^{}` peel
        // (the target commit), like `git-upload-pack --advertise-refs`.
        let dir = tempdir().unwrap();
        let repo = dir.path().join("work");
        assert!(
            run_git(None, ["init", repo.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        for (k, v) in [
            ("user.name", "Local Tester"),
            ("user.email", "local@test"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            run_git(Some(&repo), ["config", k, v]).status().unwrap();
        }
        std::fs::write(repo.join("a.txt"), "content").unwrap();
        run_git(Some(&repo), ["add", "a.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c1"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&repo), ["tag", "-a", "v1", "-m", "release v1"])
                .status()
                .unwrap()
                .success()
        );
        let commit = String::from_utf8(
            run_git(Some(&repo), ["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let client = LocalClient::from_path(&repo).unwrap();
        let result = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();

        assert!(
            result.refs.iter().any(|r| r._ref == "refs/tags/v1"),
            "the annotated tag ref should be advertised: {:?}",
            result
                .refs
                .iter()
                .map(|r| r._ref.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            result
                .refs
                .iter()
                .any(|r| r._ref == "refs/tags/v1^{}" && r._hash == commit),
            "the peeled tag ref should point at the commit {commit}: {:?}",
            result
                .refs
                .iter()
                .map(|r| r._ref.clone())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn fetch_objects_produces_pack_stream() {
        let temp = tempdir().unwrap();
        let remote_path = temp.path().join("remote.git");
        let work_path = temp.path().join("work");

        assert!(
            run_git(None, ["init", "--bare", remote_path.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(None, ["init", work_path.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&work_path), ["config", "user.name", "Local Tester"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&work_path), ["config", "user.email", "local@test"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&work_path), ["config", "commit.gpgsign", "false"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(work_path.join("README.md"), "hello world").unwrap();
        assert!(
            run_git(Some(&work_path), ["add", "README.md"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&work_path), ["commit", "-m", "initial commit"])
                .status()
                .unwrap()
                .success()
        );

        let branch = String::from_utf8(
            run_git(Some(&work_path), ["rev-parse", "--abbrev-ref", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        assert!(
            run_git(
                Some(&work_path),
                ["remote", "add", "origin", remote_path.to_str().unwrap()],
            )
            .status()
            .unwrap()
            .success()
        );
        assert!(
            run_git(
                Some(&work_path),
                ["push", "origin", &format!("HEAD:refs/heads/{branch}"),],
            )
            .status()
            .unwrap()
            .success()
        );

        let head = String::from_utf8(
            run_git(Some(&work_path), ["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        let client = LocalClient::from_path(&remote_path).unwrap();
        let refs = client
            .discovery_reference(ServiceType::UploadPack)
            .await
            .unwrap();
        assert!(!refs.refs.is_empty());

        let want = vec![head];
        let have = Vec::new();
        let stream = client
            .fetch_objects(&have, &want, &[], None, None)
            .await
            .unwrap();
        let mut reader = StreamReader::new(stream);
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.unwrap();
        assert!(buf.windows(4).any(|w| w == b"PACK"));
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial(env)]
    async fn fetch_objects_propagates_reachable_commit_walk_errors() {
        let repo_dir = tempdir().unwrap();
        setup_with_new_libra_in(repo_dir.path()).await;

        let client = LocalClient::from_path(repo_dir.path()).unwrap();
        let want = vec!["not-a-valid-hash".to_string()];
        let error = match client.fetch_objects(&[], &want, &[], None, None).await {
            Ok(_) => panic!("invalid want should fail instead of returning an empty pack"),
            Err(error) => error,
        };

        let message = error.to_string();
        assert!(
            message.contains("failed to walk reachable commits for 'not-a-valid-hash'"),
            "fetch_objects should preserve the failing want hash, got: {message}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial(cwd, env)]
    async fn with_repo_current_dir_restores_current_dir_when_task_is_cancelled() {
        let caller_dir = tempdir().unwrap();
        let repo_dir = tempdir().unwrap();
        let _guard = ChangeDirGuard::new(caller_dir.path());
        setup_with_new_libra_in(repo_dir.path()).await;

        let client = LocalClient::from_path(repo_dir.path()).unwrap();
        let original_dir = env::current_dir().unwrap();
        let repo_storage_dir = client.repo_path().to_path_buf();
        let (entered_tx, entered_rx) = oneshot::channel();

        let handle = tokio::spawn({
            let client = client.clone();
            async move {
                let _ = client
                    .with_repo_current_dir(|| async move {
                        let _ = entered_tx.send(env::current_dir().unwrap());
                        pending::<()>().await;
                        #[allow(unreachable_code)]
                        Ok::<(), IoError>(())
                    })
                    .await;
            }
        });

        let entered_dir = entered_rx.await.unwrap();
        assert_eq!(
            fs::canonicalize(entered_dir).unwrap(),
            fs::canonicalize(repo_storage_dir).unwrap()
        );

        handle.abort();
        let _ = handle.await;

        assert_eq!(
            fs::canonicalize(env::current_dir().unwrap()).unwrap(),
            fs::canonicalize(original_dir).unwrap(),
            "aborted local protocol operation should restore caller cwd",
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial(cwd, env)]
    async fn with_repo_current_dir_serializes_concurrent_operations() {
        let caller_dir = tempdir().unwrap();
        let repo_a = tempdir().unwrap();
        let repo_b = tempdir().unwrap();
        let _guard = ChangeDirGuard::new(caller_dir.path());
        setup_with_new_libra_in(repo_a.path()).await;
        setup_with_new_libra_in(repo_b.path()).await;

        let client_a = LocalClient::from_path(repo_a.path()).unwrap();
        let client_b = LocalClient::from_path(repo_b.path()).unwrap();
        let repo_a_storage_dir = client_a.repo_path().to_path_buf();
        let repo_b_storage_dir = client_b.repo_path().to_path_buf();
        let original_dir = env::current_dir().unwrap();
        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel::<(u8, PathBuf)>();
        let (release_tx, release_rx) = oneshot::channel::<()>();

        let handle_a = tokio::spawn({
            let client = client_a.clone();
            let entered_tx = entered_tx.clone();
            async move {
                client
                    .with_repo_current_dir(|| async move {
                        let _ = entered_tx.send((1, env::current_dir().unwrap()));
                        let _ = release_rx.await;
                        Ok::<(), IoError>(())
                    })
                    .await
                    .unwrap();
            }
        });

        let (first_id, first_dir) = entered_rx.recv().await.unwrap();
        assert_eq!(first_id, 1);
        assert_eq!(
            fs::canonicalize(first_dir).unwrap(),
            fs::canonicalize(repo_a_storage_dir).unwrap()
        );

        let handle_b = tokio::spawn({
            let client = client_b.clone();
            let entered_tx = entered_tx.clone();
            async move {
                client
                    .with_repo_current_dir(|| async move {
                        let _ = entered_tx.send((2, env::current_dir().unwrap()));
                        Ok::<(), IoError>(())
                    })
                    .await
                    .unwrap();
            }
        });

        assert!(
            timeout(Duration::from_millis(100), entered_rx.recv())
                .await
                .is_err(),
            "concurrent local protocol operations should serialize cwd changes",
        );

        release_tx.send(()).unwrap();

        let (second_id, second_dir) = timeout(Duration::from_secs(5), entered_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second_id, 2);
        assert_eq!(
            fs::canonicalize(second_dir).unwrap(),
            fs::canonicalize(repo_b_storage_dir).unwrap()
        );

        handle_a.await.unwrap();
        handle_b.await.unwrap();

        assert_eq!(
            fs::canonicalize(env::current_dir().unwrap()).unwrap(),
            fs::canonicalize(original_dir).unwrap(),
            "serialized local protocol operations should restore caller cwd",
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(cwd, env)]
    async fn with_repo_current_dir_acquires_test_cwd_lock_before_local_protocol_lock() {
        let repo_dir = tempdir().unwrap();
        setup_with_new_libra_in(repo_dir.path()).await;
        let client = LocalClient::from_path(repo_dir.path()).unwrap();
        let (_probe, before_test_cwd_lock, mut after_local_protocol_lock) =
            test_support::arm_local_protocol_cwd_lock_probe(client.repo_path());
        let mut cwd_lock_holder = DedicatedCwdLockHolder::acquire();

        let operation = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .with_repo_current_dir(|| async { Ok::<(), IoError>(()) })
                    .await
            }
        });

        timeout(Duration::from_secs(1), before_test_cwd_lock)
            .await
            .expect("operation should reach the test cwd lock")
            .expect("cwd lock probe should remain armed");
        let acquired_local_protocol_lock_while_cwd_was_held =
            timeout(Duration::from_millis(100), &mut after_local_protocol_lock)
                .await
                .is_ok();

        cwd_lock_holder.release();

        assert!(
            !acquired_local_protocol_lock_while_cwd_was_held,
            "a local protocol operation must wait for the test cwd lock before it can hold the local protocol lock",
        );
        timeout(Duration::from_secs(5), operation)
            .await
            .expect("operation should complete after the cwd lock is released")
            .expect("local protocol operation task should not panic")
            .expect("local protocol operation should succeed");
    }

    /// M-BOUND topology: `c1←c2←c3`(main), `c2←dev1`(dev), tag `v1`→c1, `refs/mr/1`→c2.
    struct Gdeep {
        _dir: tempfile::TempDir,
        git_dir: PathBuf,
        c1: String,
        c2: String,
        c3: String,
        dev1: String,
    }

    fn git_rev_parse(repo: &Path, spec: &str) -> String {
        String::from_utf8(
            run_git(Some(repo), ["rev-parse", spec])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    fn build_gdeep() -> Gdeep {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("gdeep");
        assert!(
            run_git(None, ["init", "-b", "main", repo.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        for (k, v) in [
            ("user.name", "Local Tester"),
            ("user.email", "local@test"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            run_git(Some(&repo), ["config", k, v]).status().unwrap();
        }
        fs::write(repo.join("f.txt"), "c1\n").unwrap();
        run_git(Some(&repo), ["add", "f.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c1"])
                .status()
                .unwrap()
                .success()
        );
        let c1 = git_rev_parse(&repo, "HEAD");
        fs::write(repo.join("f.txt"), "c2\n").unwrap();
        run_git(Some(&repo), ["add", "f.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c2"])
                .status()
                .unwrap()
                .success()
        );
        let c2 = git_rev_parse(&repo, "HEAD");
        fs::write(repo.join("f.txt"), "c3\n").unwrap();
        run_git(Some(&repo), ["add", "f.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "c3"])
                .status()
                .unwrap()
                .success()
        );
        let c3 = git_rev_parse(&repo, "HEAD");
        assert!(
            run_git(Some(&repo), ["checkout", "-b", "dev", &c2])
                .status()
                .unwrap()
                .success()
        );
        fs::write(repo.join("dev.txt"), "dev1\n").unwrap();
        run_git(Some(&repo), ["add", "dev.txt"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["commit", "-m", "dev1"])
                .status()
                .unwrap()
                .success()
        );
        let dev1 = git_rev_parse(&repo, "HEAD");
        run_git(Some(&repo), ["checkout", "main"]).status().unwrap();
        assert!(
            run_git(Some(&repo), ["tag", "-a", "v1", "-m", "v1", &c1])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            run_git(Some(&repo), ["update-ref", "refs/mr/1", &c2])
                .status()
                .unwrap()
                .success()
        );
        Gdeep {
            git_dir: repo.join(".git"),
            _dir: dir,
            c1,
            c2,
            c3,
            dev1,
        }
    }

    fn collect_gdeep(
        gdeep: &Gdeep,
        want: &[&str],
        depth: Option<usize>,
    ) -> (Vec<String>, Vec<String>) {
        let hash_kind = git_repo_hash_kind(&gdeep.git_dir).expect("gdeep fixture is sha1");
        let _hash_guard = HashKindRestoreGuard::switch_to(hash_kind);
        let storage =
            ClientStorage::try_init_local(gdeep.git_dir.join("objects")).expect("storage");
        let wants: Vec<String> = want.iter().map(|oid| (*oid).to_string()).collect();
        let (spool, shallow, _unshallow) = collect_git_repo_object_spool(
            &storage,
            &gdeep.git_dir,
            &wants,
            &[],
            &[],
            depth,
            false,
            None,
            hash_kind,
        )
        .unwrap();
        let mut reader = spool.open_reader().unwrap();
        let mut batch = Vec::new();
        let mut commits: Vec<String> = Vec::new();
        while reader.read_batch(64, &mut batch).unwrap() > 0 {
            for (oid, obj_type) in batch.drain(..) {
                if obj_type == ObjectType::Commit {
                    commits.push(oid.to_string());
                }
            }
        }
        commits.sort();
        (commits, shallow)
    }

    #[test]
    fn load_git_repo_shallow_uses_source_hash_kind() {
        let dir = tempdir().expect("tempdir");
        let _ambient = HashKindRestoreGuard::switch_to(HashKind::Blake3);
        for (config, kind, oid) in [
            (
                "[core]\nrepositoryformatversion = 0\n",
                HashKind::Sha1,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            // B3-12: sha256 is only meaningful under repositoryformatversion=1
            // (fail-closed; the old substring heuristic is gone).
            (
                "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectFormat = sha256\n",
                HashKind::Sha256,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            ),
        ] {
            fs::write(dir.path().join("config"), config).expect("write Git config");
            fs::write(dir.path().join("shallow"), format!("{oid}\n"))
                .expect("write Git shallow file");
            let shallow = load_git_repo_shallow(dir.path()).expect("parse Git shallow file");
            let hash = ObjectHash::from_hex_for_kind(kind, oid).expect("source hash");
            assert!(shallow.is_boundary(&hash));
            assert_eq!(
                shallow.oids().iter().next().map(ObjectHash::kind),
                Some(kind)
            );
        }
    }

    #[test]
    fn collect_git_repo_entries_depth1_single_want_is_b1() {
        let gdeep = build_gdeep();
        let (commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c3], Some(1));
        assert_eq!(shallow, vec![gdeep.c3.clone()], "B1 boundary");
        assert_eq!(commits, vec![gdeep.c3.clone()], "B1 sends only the tip");
    }

    #[test]
    fn collect_git_repo_entries_depth1_union_is_b2() {
        let gdeep = build_gdeep();
        let (commits, shallow) =
            collect_gdeep(&gdeep, &[&gdeep.c3, &gdeep.c1, &gdeep.dev1], Some(1));
        let mut expected_commits = vec![gdeep.c1.clone(), gdeep.c3.clone(), gdeep.dev1.clone()];
        expected_commits.sort();
        assert_eq!(commits, expected_commits, "B2 does not send c2");
        assert_eq!(
            shallow,
            {
                let mut expected = vec![gdeep.c1.clone(), gdeep.c3.clone(), gdeep.dev1.clone()];
                expected.sort();
                expected
            },
            "B2 boundaries"
        );
    }

    #[test]
    fn collect_git_repo_entries_depth2_single_want_is_b3() {
        let gdeep = build_gdeep();
        let (commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c3], Some(2));
        let mut expected_commits = vec![gdeep.c2.clone(), gdeep.c3.clone()];
        expected_commits.sort();
        assert_eq!(commits, expected_commits, "B3 sends two commits");
        assert_eq!(shallow, vec![gdeep.c2.clone()], "B3 boundary is c2");
    }

    #[test]
    fn collect_git_repo_entries_root_depth1_is_b4() {
        let gdeep = build_gdeep();
        let (commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c1], Some(1));
        assert_eq!(commits, vec![gdeep.c1.clone()]);
        assert_eq!(shallow, vec![gdeep.c1.clone()], "B4 root at cutoff");
    }

    #[test]
    fn collect_git_repo_entries_depth_past_history_is_b5() {
        let gdeep = build_gdeep();
        let (commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c3], Some(10));
        let mut expected = vec![gdeep.c1.clone(), gdeep.c2.clone(), gdeep.c3.clone()];
        expected.sort();
        assert_eq!(commits, expected, "B5 sends full history");
        assert!(shallow.is_empty(), "B5 writes no shallow file");
    }

    #[test]
    fn collect_git_repo_entries_union_does_not_mark_shared_parent_shallow() {
        let gdeep = build_gdeep();
        // c3 at depth 2 includes c2; the tag want also includes c1. c2 is not a
        // boundary because its parent was sent by the other want (ADR-CL-02).
        let (_commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c3, &gdeep.c1], Some(2));
        assert!(
            !shallow.contains(&gdeep.c2),
            "shared parent already sent is not a boundary: {shallow:?}"
        );
    }

    #[test]
    fn collect_git_repo_entries_merges_source_shallow_boundaries() {
        let gdeep = build_gdeep();
        fs::write(gdeep.git_dir.join("shallow"), format!("{}\n", gdeep.c2)).unwrap();
        let (commits, shallow) = collect_gdeep(&gdeep, &[&gdeep.c3], None);
        assert!(commits.contains(&gdeep.c3), "tip is sent");
        assert!(commits.contains(&gdeep.c2), "shallow tip is still sent");
        assert!(
            !commits.contains(&gdeep.c1),
            "walk must stop at the source shallow boundary"
        );
        assert_eq!(
            shallow,
            vec![gdeep.c2.clone()],
            "source shallow merges into the result"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial(residency)]
    async fn git_repo_fetch_streams_entries_with_bounded_residency() {
        use std::{io::Write as _, process::Stdio};

        use futures_util::StreamExt;

        let dir = tempdir().unwrap();
        let repo = dir.path().join("large-git-src.git");
        assert!(
            run_git(None, ["init", "--bare", repo.to_str().unwrap()])
                .status()
                .unwrap()
                .success()
        );

        // Build a 2 500-blob commit via `git fast-import` so the fixture
        // exceeds the bounded channel capacity (256) and 1 000-entry R2 bound
        // in milliseconds.
        let blob_count = 2_500_usize;
        let mut import = run_git(Some(&repo), ["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git fast-import");
        {
            let stdin = import.stdin.as_mut().expect("fast-import stdin");
            writeln!(stdin, "commit refs/heads/main").unwrap();
            writeln!(
                stdin,
                "committer Tester <tester@example.com> 1700000000 +0000"
            )
            .unwrap();
            writeln!(stdin, "data 12").unwrap();
            writeln!(stdin, "bulk import\n").unwrap();
            for i in 0..blob_count {
                let body = format!("file-{i:05}-{}", "a".repeat(256));
                writeln!(stdin, "M 100644 inline f{i:05}.txt").unwrap();
                writeln!(stdin, "data {}", body.len()).unwrap();
                stdin.write_all(body.as_bytes()).unwrap();
                writeln!(stdin).unwrap();
            }
            writeln!(stdin, "done").unwrap();
        }
        let import_out = import.wait_with_output().unwrap();
        assert!(
            import_out.status.success(),
            "git fast-import failed: {}",
            String::from_utf8_lossy(&import_out.stderr)
        );
        let head = git_rev_parse(&repo, "refs/heads/main");

        let client = LocalClient::from_path(&repo).unwrap();
        let probe_guard = test_support::arm_residency_probe(client.repo_path());

        let mut stream = client
            .fetch_objects(&[], std::slice::from_ref(&head), &[], None, None)
            .await
            .expect("fetch_objects should start streaming");

        // Read the first yielded chunk (`NAK\n`), then pause briefly so the
        // background decoder & encoder hit bounded-channel backpressure.
        let first = timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("first frame in budget")
            .expect("stream non-empty")
            .expect("first frame ok");
        assert_eq!(first.as_ref(), b"0008NAK\n");
        tokio::time::sleep(Duration::from_millis(120)).await;

        let mut wire_chunks = vec![first];
        let mut max_frame_len = 0_usize;
        while let Some(chunk) = timeout(Duration::from_secs(30), stream.next())
            .await
            .expect("stream chunk in budget")
        {
            let bytes = chunk.expect("stream chunk ok");
            max_frame_len = max_frame_len.max(bytes.len());
            wire_chunks.push(bytes);
        }

        let probe = probe_guard.probe();
        let total_decoded = probe.total_decoded();
        let peak_resident = probe.peak_resident();
        assert!(
            total_decoded >= blob_count + 2,
            "expected at least {} decoded entries (blobs + tree + commit), got {total_decoded}",
            blob_count + 2
        );
        assert!(
            peak_resident <= GIT_REPO_STREAM_CHANNEL_CAPACITY + GIT_REPO_DECODE_BATCH_SIZE,
            "peak resident decoded entries ({peak_resident}) exceeded bounded ceiling ({})",
            GIT_REPO_STREAM_CHANNEL_CAPACITY + GIT_REPO_DECODE_BATCH_SIZE
        );
        assert!(
            peak_resident <= 1_000 + GIT_REPO_DECODE_BATCH_SIZE,
            "peak resident entries ({peak_resident}) must satisfy M-MEM R2 (<= 1000 + batch)"
        );
        assert!(
            max_frame_len <= SIDEBAND_CHUNK_SIZE + 9,
            "streamed sideband frame ({max_frame_len} B) must stay bounded to one chunk"
        );

        // Verify OID spool temp file was deleted after completion.
        let first_spools = probe.spool_paths();
        assert_eq!(first_spools.len(), 1, "expected one OID spool file");
        for spool_path in &first_spools {
            assert!(
                !spool_path.exists(),
                "OID spool file '{}' must be cleaned up after completion",
                spool_path.display()
            );
        }

        // Verify the streamed wire response decodes to a valid pack with all objects.
        let mut wire = Vec::new();
        for chunk in wire_chunks {
            wire.extend_from_slice(&chunk);
        }
        let mut cursor = wire.as_slice();
        let mut pack = Vec::new();
        let mut saw_flush = false;
        while cursor.len() >= 4 {
            let len_str = std::str::from_utf8(&cursor[..4]).unwrap();
            let pkt_len = usize::from_str_radix(len_str, 16).unwrap();
            if pkt_len == 0 {
                saw_flush = true;
                break;
            }
            let payload = &cursor[4..pkt_len];
            cursor = &cursor[pkt_len..];
            if payload == b"NAK\n" {
                continue;
            }
            assert_eq!(payload[0], 1, "expected sideband channel 1");
            assert!(
                payload.len() - 1 <= SIDEBAND_CHUNK_SIZE,
                "sideband payload {} exceeds {SIDEBAND_CHUNK_SIZE}",
                payload.len() - 1
            );
            pack.extend_from_slice(&payload[1..]);
        }
        assert!(saw_flush, "expected trailing flush packet");
        assert_eq!(&pack[..4], b"PACK");
        let pack_obj_count = u32::from_be_bytes(pack[8..12].try_into().unwrap()) as usize;
        assert_eq!(pack_obj_count, total_decoded);
        let payload_len = pack.len() - HashKind::Sha1.size();
        let expected_checksum = ObjectHash::new_for_kind(HashKind::Sha1, &pack[..payload_len]);
        assert_eq!(&pack[payload_len..], expected_checksum.as_ref());

        // Early stream drop must abort the decoder and clean up its OID spool file.
        let mut dropped_stream = client
            .fetch_objects(&[], std::slice::from_ref(&head), &[], None, None)
            .await
            .expect("second fetch_objects");
        let _ = dropped_stream.next().await;
        drop(dropped_stream);

        let all_spools = probe.spool_paths();
        assert_eq!(all_spools.len(), 2, "expected second OID spool file");
        let dropped_spool = &all_spools[1];
        let mut cleaned = false;
        for _ in 0..50 {
            if !dropped_spool.exists() {
                cleaned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            cleaned,
            "OID spool file '{}' must be cleaned up when FetchStream is dropped early",
            dropped_spool.display()
        );
    }

    #[test]
    fn parse_upload_pack_command_accepts_env_quotes_and_escaped_spaces() {
        let env_cmd =
            parse_upload_pack_command("GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack")
                .expect("env prefix + program");
        assert_eq!(
            env_cmd.envs,
            vec![(
                "GIT_TEST_ASSUME_DIFFERENT_OWNER".to_string(),
                "true".to_string()
            )]
        );
        assert_eq!(env_cmd.program, "git-upload-pack");
        assert!(env_cmd.args.is_empty());

        let quoted = parse_upload_pack_command(
            r#"FOO="bar baz" '/opt/my bin/git' upload-pack --strict --opt='x y'"#,
        )
        .expect("quoted env, program, and args");
        assert_eq!(
            quoted.envs,
            vec![("FOO".to_string(), "bar baz".to_string())]
        );
        assert_eq!(quoted.program, "/opt/my bin/git");
        assert_eq!(quoted.args, vec!["upload-pack", "--strict", "--opt=x y"]);

        let escaped = parse_upload_pack_command(r#"/opt/my\ bin/git-upload-pack --flag"#)
            .expect("backslash-escaped space");
        assert!(escaped.envs.is_empty());
        assert_eq!(escaped.program, "/opt/my bin/git-upload-pack");
        assert_eq!(escaped.args, vec!["--flag"]);
    }

    #[cfg(windows)]
    #[test]
    fn parse_local_upload_pack_command_preserves_windows_and_unc_paths() {
        let native = parse_local_upload_pack_command(r"C:\tools\git-upload-pack.exe")
            .expect("parse native Windows upload-pack path");
        assert_eq!(native.program, r"C:\tools\git-upload-pack.exe");
        assert!(native.args.is_empty());

        let unc = parse_local_upload_pack_command(r#""\\srv\share\up.exe" --strict"#)
            .expect("parse quoted UNC upload-pack path");
        assert_eq!(unc.program, r"\\srv\share\up.exe");
        assert_eq!(unc.args, vec!["--strict"]);
    }

    #[cfg(windows)]
    #[test]
    fn parse_local_upload_pack_command_rejects_shell_metacharacters() {
        for bad in [
            "git-upload-pack; touch C:\\pwned",
            "git-upload-pack | more",
            "git-upload-pack $(id)",
            "git-upload-pack `id`",
        ] {
            let err = parse_local_upload_pack_command(bad)
                .expect_err("Windows local upload-pack must reject shell metacharacters");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn spawn_custom_upload_pack_runs_windows_cmd_wrapper() {
        let dir = tempdir().expect("create cmd wrapper test dir");
        let marker = dir.path().join("ran.txt");
        let wrapper = dir.path().join("up.cmd");
        std::fs::write(
            &wrapper,
            format!(
                "@echo off\r\necho %CUSTOM_FLAG%_%~1> \"{}\"\r\n",
                marker.display()
            ),
        )
        .expect("write cmd wrapper");
        let spec = format!("CUSTOM_FLAG=ok \"{}\"", wrapper.display());
        let mut child = spawn_custom_upload_pack(&spec, dir.path())
            .await
            .expect("spawn cmd wrapper");
        let status = child.wait().await.expect("wait for cmd wrapper");
        assert!(status.success(), "cmd wrapper exited with {status}");
        assert_eq!(
            std::fs::read_to_string(&marker)
                .expect("read cmd wrapper marker")
                .trim(),
            format!("ok_{}", dir.path().display())
        );
    }

    #[test]
    fn parse_upload_pack_command_rejects_shell_metacharacters_and_malformed_input() {
        for bad in [
            "",
            "   ",
            "''",
            "FOO=bar",
            "git-upload-pack; touch /tmp/pwned",
            "git-upload-pack | cat",
            "git-upload-pack && id",
            "git-upload-pack &",
            "git-upload-pack $(id)",
            "git-upload-pack `id`",
            "git-upload-pack \"$(id)\"",
            "git-upload-pack \"`id`\"",
            "git-upload-pack > /tmp/out",
            "git-upload-pack < /etc/passwd",
            "git-upload-pack\nid",
            "git-upload-pack\rid",
            "git-upload-pack\0id",
            "git-upload-pack 'unterminated",
            "git-upload-pack \"unterminated",
            "git-upload-pack \\",
        ] {
            let err = parse_upload_pack_command(bad)
                .expect_err(&format!("must reject unsafe upload-pack spec: {bad:?}"));
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "expected InvalidInput for {bad:?}, got {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_custom_upload_pack_rejects_injection_without_executing_shell() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().expect("tempdir");
        let sentinel = dir.path().join("pwned");
        let malicious = format!("git-upload-pack; touch {}", sentinel.display());
        let err = spawn_custom_upload_pack(&malicious, dir.path())
            .await
            .expect_err("shell injection in upload-pack must be rejected");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            !sentinel.exists(),
            "shell injection must never execute side effects"
        );

        // Quoted executable path with spaces works directly without invoking `sh -c`.
        let spaced_dir = dir.path().join("dir with spaces");
        fs::create_dir_all(&spaced_dir).expect("create spaced dir");
        let log_file = dir.path().join("ran.log");
        let wrapper = spaced_dir.join("up.sh");
        fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nprintf '%s|%s' \"$CUSTOM_FLAG\" \"$1\" > '{}'\n",
                log_file.display()
            ),
        )
        .expect("write wrapper");
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");

        let spec = format!("CUSTOM_FLAG='ok val' '{}'", wrapper.display());
        let mut child = spawn_custom_upload_pack(&spec, dir.path())
            .await
            .expect("spawn quoted wrapper");
        let status = child.wait().await.expect("wait wrapper");
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(&log_file).expect("read log"),
            format!("ok val|{}", dir.path().display())
        );
    }

    #[test]
    fn upload_pack_filter_policy_evaluates_git_and_libra_rules() {
        // Empty policy keeps direct local permissive, while server mode stays disabled.
        let empty = UploadPackFilterPolicy::default();
        assert!(!empty.is_server_filtering_enabled());
        assert!(!empty.should_enforce_local_filter());
        assert!(
            empty
                .validate_local_filter(&ObjectFilter::BlobNone, None)
                .is_ok()
        );
        assert!(
            empty
                .validate_server_filter(&ObjectFilter::BlobNone, None)
                .is_err()
        );

        // Git INI parsing with subsection, comments, mixed case, maxDepth, and combine fallback.
        let git_cfg = r#"
[uploadpack]
    allowFilter = true
[uploadpackfilter]
    allow = false # fallback denies unlisted filters
[uploadpackfilter "blob:none"]
    Allow = true
[uploadpackfilter "tree"]
    allow = true
    maxDepth = 1
[uploadpackfilter "combine"]
    allow = true
"#;
        let entries = parse_git_config_entries_for_policy(git_cfg);
        let policy = UploadPackFilterPolicy::from_entries(
            entries.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        )
        .expect("parse git config policy");
        assert!(policy.is_server_filtering_enabled());
        assert!(
            policy
                .validate_server_filter(&ObjectFilter::BlobNone, None)
                .is_ok()
        );
        assert!(
            policy
                .validate_server_filter(&ObjectFilter::TreeDepth(1), None)
                .is_ok()
        );
        let depth_err = policy
            .validate_server_filter(&ObjectFilter::TreeDepth(2), None)
            .expect_err("tree:2 must exceed maxDepth 1");
        assert!(depth_err.contains("exceeds maxDepth 1"));
        assert!(
            policy
                .validate_server_filter(&ObjectFilter::BlobLimit(64), None)
                .is_err(),
            "blob:limit falls back to uploadpackfilter.allow=false"
        );
        let combined_ok = ObjectFilter::parse_spec("combine:blob:none+tree:1").expect("parse");
        assert!(policy.validate_server_filter(&combined_ok, None).is_ok());
        let combined_bad = ObjectFilter::parse_spec("combine:blob:none+tree:2").expect("parse");
        let combined_err = policy
            .validate_server_filter(&combined_bad, None)
            .expect_err("combine must enforce sub-filter maxDepth");
        assert!(combined_err.contains("exceeds maxDepth 1"));

        // Invalid boolean / negative maxDepth fail closed.
        assert!(
            UploadPackFilterPolicy::from_entries([("uploadpack.allowfilter", "notabool")]).is_err()
        );
        assert!(
            UploadPackFilterPolicy::from_entries([("uploadpackfilter.tree.maxDepth", "-1")])
                .is_err()
        );

        // `tree.allow` unset falls back to `uploadpackfilter.allow` while still checking `maxDepth`.
        let fallback_policy = UploadPackFilterPolicy::from_entries([
            ("uploadpackfilter.allow", "true"),
            ("uploadpackfilter.tree.maxDepth", "0"),
        ])
        .expect("parse fallback maxDepth");
        assert!(
            fallback_policy
                .validate_local_filter(&ObjectFilter::TreeDepth(0), None)
                .is_ok()
        );
        assert!(
            fallback_policy
                .validate_local_filter(&ObjectFilter::TreeDepth(1), None)
                .is_err()
        );

        // Single-element raw `combine:blob:none` honors `uploadpackfilter.combine.allow=false`.
        let no_combine = UploadPackFilterPolicy::from_entries([
            ("uploadpack.allowfilter", "true"),
            ("uploadpackfilter.combine.allow", "false"),
        ])
        .expect("parse no-combine");
        let single_combine = ObjectFilter::parse_spec("combine:blob:none").expect("parse");
        assert!(
            no_combine
                .validate_server_filter(&single_combine, Some("combine:blob:none"))
                .is_err()
        );
    }

    #[test]
    fn load_git_upload_pack_filter_policy_fails_closed_on_error_and_oversize() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Missing config defaults permissively.
        assert_eq!(
            load_git_upload_pack_filter_policy(dir.path()).expect("missing config allowed"),
            UploadPackFilterPolicy::default()
        );

        // Unreadable / non-regular config (e.g. a directory named `config`) must fail closed.
        let cfg_dir = tempfile::tempdir().expect("tempdir dir-config");
        fs::create_dir(cfg_dir.path().join("config")).expect("create dir named config");
        assert!(
            load_git_upload_pack_filter_policy(cfg_dir.path()).is_err(),
            "directory at git config path must fail closed"
        );

        // Oversized config (> 1 MiB) must fail closed without reading unboundedly.
        let big_dir = tempfile::tempdir().expect("tempdir big-config");
        let big_payload = format!(
            "[core]\n\tbare = true\n# {}\n",
            "x".repeat((MAX_GIT_CONFIG_POLICY_BYTES as usize) + 16)
        );
        fs::write(big_dir.path().join("config"), big_payload).expect("write oversized config");
        let oversize_err = load_git_upload_pack_filter_policy(big_dir.path())
            .expect_err("oversized config must fail closed");
        assert!(oversize_err.contains("exceeds"), "err={oversize_err}");

        // Included config `[include] path = ...` must be enforced.
        let inc_dir = tempfile::tempdir().expect("tempdir include");
        fs::write(
            inc_dir.path().join("deny.inc"),
            "[uploadpack]\n\tallowfilter = false\n",
        )
        .unwrap();
        fs::write(
            inc_dir.path().join("config"),
            "[include]\n\tpath = deny.inc\n",
        )
        .unwrap();
        let inc_policy =
            load_git_upload_pack_filter_policy(inc_dir.path()).expect("include policy loads");
        assert!(
            inc_policy
                .validate_local_filter(&ObjectFilter::BlobNone, None)
                .is_err()
        );

        // Conditional `[includeIf "gitdir:..."]` and `[includeIf "onbranch:..."]` must apply.
        let cond_dir = tempfile::tempdir().expect("tempdir includeIf");
        fs::write(cond_dir.path().join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            cond_dir.path().join("cond.inc"),
            "[uploadpackfilter]\n\tallow = false\n",
        )
        .unwrap();
        fs::write(
            cond_dir.path().join("config"),
            "[includeIf \"onbranch:main\"]\n\tpath = cond.inc\n",
        )
        .unwrap();
        let cond_policy =
            load_git_upload_pack_filter_policy(cond_dir.path()).expect("onbranch policy loads");
        assert!(
            cond_policy
                .validate_local_filter(&ObjectFilter::BlobNone, None)
                .is_err()
        );

        // Unknown `[includeIf "..."]` must fail closed.
        let unk_dir = tempfile::tempdir().expect("tempdir unknown includeIf");
        fs::write(
            unk_dir.path().join("config"),
            "[includeIf \"hasconfig:remote.*.url:https://example.com\"]\n\tpath = extra.inc\n",
        )
        .unwrap();
        assert!(
            load_git_upload_pack_filter_policy(unk_dir.path()).is_err(),
            "unknown includeIf condition must fail closed"
        );

        // Circular include must fail closed.
        let cyc_dir = tempfile::tempdir().expect("tempdir cycle");
        fs::write(
            cyc_dir.path().join("config"),
            "[include]\n\tpath = config\n",
        )
        .unwrap();
        assert!(
            load_git_upload_pack_filter_policy(cyc_dir.path()).is_err(),
            "cyclic include must fail closed"
        );

        // Aggregate bytes across included files > 1 MiB must fail closed.
        let agg_dir = tempfile::tempdir().expect("tempdir aggregate size");
        let half = format!("[core]\n# {}\n", "y".repeat(600 * 1024));
        fs::write(agg_dir.path().join("a.inc"), &half).unwrap();
        fs::write(agg_dir.path().join("b.inc"), &half).unwrap();
        fs::write(
            agg_dir.path().join("config"),
            "[include]\n\tpath = a.inc\n[include]\n\tpath = b.inc\n",
        )
        .unwrap();
        let agg_err = load_git_upload_pack_filter_policy(agg_dir.path())
            .expect_err("aggregate include > 1 MiB must fail closed");
        assert!(
            agg_err.contains("exceeds") || agg_err.contains("budget"),
            "err={agg_err}"
        );
    }

    #[tokio::test]
    async fn custom_upload_pack_enforces_local_filter_policy_before_spawning() {
        let repo = tempfile::tempdir().expect("tempdir");
        fs::write(
            repo.path().join("config"),
            "[uploadpack]\n\tallowfilter = false\n",
        )
        .expect("write git config");

        let sentinel = repo.path().join("spawned.txt");
        let client = LocalClient {
            repo_path: repo.path().to_path_buf(),
            source_type: RepoType::GitRepo,
            upload_pack: Some(format!("sh -c 'touch {}'", sentinel.display())),
        };
        let err = client
            .fetch_objects_with_unshallow(
                &[],
                &["0123456789abcdef0123456789abcdef01234567".to_string()],
                &[],
                None,
                false,
                Some(ObjectFilter::BlobNone),
            )
            .await
            .err()
            .expect("custom upload-pack must be blocked when allowfilter = false");
        assert!(
            err.to_string().contains("uploadpack.allowfilter is false"),
            "err={err}"
        );
        assert!(
            !sentinel.exists(),
            "custom upload-pack must not be spawned if filter policy rejects the request"
        );
    }

    #[test]
    fn standalone_pack_objects_filter_trace_fallback_writes_to_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let trace_file = dir.path().join("trace.log");
        emit_pack_objects_filter_trace_with_env("blob:none", None, Some(trace_file.as_os_str()));
        let content = fs::read_to_string(&trace_file).expect("read trace file");
        assert_eq!(
            content,
            "trace: run_command: git pack-objects --revs --thin --stdout --filter=blob:none\n"
        );
    }
}
