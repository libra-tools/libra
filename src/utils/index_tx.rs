//! Per-index transactional publisher and resolve-undo journal (ADR-I1041-04).
//!
//! Every production index publish/remove goes through this module under a
//! blocking exclusive file lock anchored on the full index path
//! (`<index>.index-tx.lock`). Companion files are likewise keyed by the full
//! index path (`<index>.resolve-undo`, `<index>.index-tx-epoch`), so temporary
//! preview indexes created in `.libra/` never collide with the real index.
//!
//! Record validity never relies on index byte SHA-256 (which cannot detect
//! `A -> B -> A` rewrites). Instead, a record is valid if and only if the caller
//! holds `<index>.index-tx.lock`, `record.epoch == journal.epoch == epoch_state.epoch`,
//! and the current index file's `(len, mtime)` match the metadata captured right
//! after the index was atomically replaced.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use git_internal::{errors::GitError, internal::index::Index};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

/// Maximum journal size read into memory (16 MiB, ADR-I1041-04).
pub const MAX_JOURNAL_BYTES: u64 = 16_777_216;

/// Maximum epoch metadata file size read into memory (64 KiB).
const MAX_EPOCH_BYTES: u64 = 65_536;

/// Persisted epoch metadata for `<index>.index-tx-epoch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochState {
    pub epoch: u64,
    pub index_len: u64,
    pub index_mtime_secs: i64,
    pub index_mtime_nanos: u32,
}

/// Captured pre-resolution stage entry (stage 1, 2, or 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveUndoStage {
    pub mode: u32,
    pub hash: String,
}

/// One resolved conflict path stored in `<index>.resolve-undo`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveUndoRecord {
    pub epoch: u64,
    pub head: String,
    pub stage0_mode: u32,
    pub stage0_hash: String,
    pub stage1: Option<ResolveUndoStage>,
    pub stage2: Option<ResolveUndoStage>,
    pub stage3: Option<ResolveUndoStage>,
}

/// Persisted resolve-undo journal for `<index>.resolve-undo`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveUndoJournal {
    pub epoch: u64,
    pub records: BTreeMap<String, ResolveUndoRecord>,
}

/// Pre-publish conflict stage snapshot captured by `add` before clearing stages 1..=3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingResolveUndo {
    pub path: String,
    pub head: String,
    pub stage0_mode: u32,
    pub stage0_hash: String,
    pub stage1: Option<ResolveUndoStage>,
    pub stage2: Option<ResolveUndoStage>,
    pub stage3: Option<ResolveUndoStage>,
}

/// RAII exclusive lock guard on `<index>.index-tx.lock`.
pub struct IndexTxLock {
    file: fs::File,
}

impl Drop for IndexTxLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// RAII guard for Git's standard `<index>.lock` file (`O_CREAT | O_EXCL | O_NOFOLLOW`).
///
/// Always acquired strictly AFTER [`IndexTxLock`] so Libra's index publisher
/// coordinates cleanly with concurrent `git` commands (which synchronize on
/// `.libra/index.lock` / `.git/index.lock`). On drop, only the lock file
/// created by this guard is removed.
pub struct GitIndexLockGuard {
    lock_path: PathBuf,
}

impl GitIndexLockGuard {
    /// Returns the `<index>.lock` path guarded by this instance.
    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for GitIndexLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

/// Lock file path derived from the full index path.
pub fn lock_path(index_path: &Path) -> PathBuf {
    append_suffix(index_path, ".index-tx.lock")
}

/// Git-compatible lock file path (`<index>.lock`) derived from the full index path.
pub fn git_lock_path(index_path: &Path) -> PathBuf {
    append_suffix(index_path, ".lock")
}

/// Acquire Git's standard `<index>.lock` atomically without following symlinks.
///
/// Callers must already hold [`IndexTxLock`] for `index_path` to preserve the
/// strict lock hierarchy (`IndexTxLock -> GitIndexLockGuard`).
pub fn acquire_git_index_lock(index_path: &Path) -> io::Result<GitIndexLockGuard> {
    let lp = git_lock_path(index_path);
    if let Some(parent) = lp.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("Unable to create '{}': {err}", lp.display()),
            )
        })?;
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    match opts.open(&lp) {
        Ok(file) => {
            drop(file);
            Ok(GitIndexLockGuard { lock_path: lp })
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "Unable to create '{}': File exists. Another git process seems to be running in this repository",
                lp.display()
            ),
        )),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("Unable to create '{}': {err}", lp.display()),
        )),
    }
}

/// Resolve-undo journal path derived from the full index path.
pub fn journal_path(index_path: &Path) -> PathBuf {
    append_suffix(index_path, ".resolve-undo")
}

/// Epoch metadata path derived from the full index path.
pub fn epoch_path(index_path: &Path) -> PathBuf {
    append_suffix(index_path, ".index-tx-epoch")
}

/// Acquire the blocking cross-platform exclusive lock for `index_path`.
pub fn acquire_lock(index_path: &Path) -> io::Result<IndexTxLock> {
    let lp = lock_path(index_path);
    if let Some(parent) = lp.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lp)?;
    file.lock()?;
    Ok(IndexTxLock { file })
}

#[cfg(debug_assertions)]
fn failpoint_active(stage: &str) -> bool {
    std::env::var("LIBRA_TEST").is_ok_and(|v| v == "1")
        && std::env::var("LIBRA_TEST_INDEX_TX_FAIL").is_ok_and(|v| v == stage)
}

#[cfg(not(debug_assertions))]
fn failpoint_active(_stage: &str) -> bool {
    false
}

fn system_time_to_pair(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(dur) => (
            i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
            dur.subsec_nanos(),
        ),
        Err(err) => {
            let dur = err.duration();
            let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
            if dur.subsec_nanos() == 0 {
                (-secs, 0)
            } else {
                (-secs - 1, 1_000_000_000 - dur.subsec_nanos())
            }
        }
    }
}

fn index_stat_signature(index_path: &Path) -> io::Result<(u64, i64, u32)> {
    let meta = fs::metadata(index_path)?;
    let modified = meta.modified()?;
    let (secs, nanos) = system_time_to_pair(modified);
    Ok((meta.len(), secs, nanos))
}

enum BoundedReadError {
    NotFound,
    TooLarge(u64),
    Io(io::Error),
}

fn read_bounded_beneath(path: &Path, max_bytes: u64) -> Result<Vec<u8>, BoundedReadError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(file_name) = path.file_name() else {
        return Err(BoundedReadError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file name",
        )));
    };
    let root = match crate::utils::beneath::open_root(parent) {
        Ok(root) => root,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(BoundedReadError::NotFound);
        }
        Err(err) => return Err(BoundedReadError::Io(err)),
    };
    let file =
        match crate::utils::beneath::open_file_beneath_nonblocking(&root, Path::new(file_name)) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(BoundedReadError::NotFound);
            }
            Err(err) => return Err(BoundedReadError::Io(err)),
        };
    let meta = file.metadata().map_err(BoundedReadError::Io)?;
    if !meta.is_file() {
        return Err(BoundedReadError::Io(io::Error::other(
            "expected regular file",
        )));
    }
    if meta.len() > max_bytes {
        return Err(BoundedReadError::TooLarge(meta.len()));
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(BoundedReadError::Io)?;
    if (buf.len() as u64) > max_bytes {
        return Err(BoundedReadError::TooLarge(buf.len() as u64));
    }
    Ok(buf)
}

fn read_epoch_state_locked(index_path: &Path) -> Option<EpochState> {
    let ep = epoch_path(index_path);
    let bytes = match read_bounded_beneath(&ep, MAX_EPOCH_BYTES) {
        Ok(bytes) => bytes,
        Err(BoundedReadError::NotFound) => return None,
        Err(BoundedReadError::TooLarge(bytes)) => {
            tracing::warn!(
                path = %ep.display(),
                bytes,
                limit = MAX_EPOCH_BYTES,
                "index-tx epoch file exceeds size limit; treating epoch as 0"
            );
            return None;
        }
        Err(BoundedReadError::Io(err)) => {
            tracing::warn!(
                path = %ep.display(),
                error = %err,
                "failed to read index-tx epoch file; treating epoch as 0"
            );
            return None;
        }
    };
    match serde_json::from_slice::<EpochState>(&bytes) {
        Ok(state) => Some(state),
        Err(err) => {
            tracing::warn!(
                path = %ep.display(),
                error = %err,
                "corrupt index-tx epoch file; treating epoch as 0"
            );
            None
        }
    }
}

/// Read `<index>.resolve-undo` with a hard 16 MiB cap (`MAX_JOURNAL_BYTES`)
/// using symlink-safe `beneath` opening. Missing, oversized, or corrupt
/// journals are treated as empty (with a warning on oversize/corrupt input).
fn read_journal_raw_locked(index_path: &Path) -> Option<ResolveUndoJournal> {
    let jp = journal_path(index_path);
    let buf = match read_bounded_beneath(&jp, MAX_JOURNAL_BYTES) {
        Ok(buf) => buf,
        Err(BoundedReadError::NotFound) => return None,
        Err(BoundedReadError::TooLarge(bytes)) => {
            tracing::warn!(
                path = %jp.display(),
                bytes,
                limit = MAX_JOURNAL_BYTES,
                "resolve-undo journal exceeds 16 MiB limit; ignoring records"
            );
            return None;
        }
        Err(BoundedReadError::Io(err)) => {
            tracing::warn!(
                path = %jp.display(),
                error = %err,
                "failed to read resolve-undo journal; treating as empty"
            );
            return None;
        }
    };
    match serde_json::from_slice::<ResolveUndoJournal>(&buf) {
        Ok(journal) => Some(journal),
        Err(err) => {
            tracing::warn!(
                path = %jp.display(),
                error = %err,
                "corrupt resolve-undo journal; treating as empty"
            );
            None
        }
    }
}

/// Check whether the resolve-undo journal for `index_path` is valid under an
/// already-held [`IndexTxLock`].
pub fn load_valid_journal_locked(
    _lock: &IndexTxLock,
    index_path: &Path,
) -> Option<ResolveUndoJournal> {
    let state = read_epoch_state_locked(index_path)?;
    if state.epoch == 0 {
        return None;
    }
    let (len, secs, nanos) = index_stat_signature(index_path).ok()?;
    if len != state.index_len || secs != state.index_mtime_secs || nanos != state.index_mtime_nanos
    {
        return None;
    }
    let mut journal = read_journal_raw_locked(index_path)?;
    if journal.epoch != state.epoch {
        return None;
    }
    journal
        .records
        .retain(|_, record| record.epoch == state.epoch);
    Some(journal)
}

/// Convenience helper acquiring the lock and returning whether the resolve-undo
/// journal currently matches the index epoch and `(len, mtime)`.
pub fn is_valid(index_path: &Path) -> io::Result<bool> {
    let lock = acquire_lock(index_path)?;
    Ok(load_valid_journal_locked(&lock, index_path).is_some())
}

/// Convenience helper acquiring the lock and returning the valid journal if
/// epoch and index `(len, mtime)` match.
pub fn load_valid_journal(index_path: &Path) -> io::Result<Option<ResolveUndoJournal>> {
    let lock = acquire_lock(index_path)?;
    Ok(load_valid_journal_locked(&lock, index_path))
}

/// Read an active resolve-undo journal without creating or modifying any file.
/// Malformed metadata is an error so destructive maintenance cannot treat it as
/// an empty root set. Stale epochs remain invalid, as they are for unresolve.
pub fn load_valid_journal_for_gc(index_path: &Path) -> io::Result<Option<ResolveUndoJournal>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path(index_path))?;
    file.lock()?;
    let _lock = IndexTxLock { file };

    let ep = epoch_path(index_path);
    let state = match read_bounded_beneath(&ep, MAX_EPOCH_BYTES) {
        Ok(bytes) => serde_json::from_slice::<EpochState>(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt index-tx epoch '{}': {error}", ep.display()),
            )
        })?,
        Err(BoundedReadError::NotFound) => return Ok(None),
        Err(BoundedReadError::TooLarge(bytes)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "index-tx epoch '{}' exceeds {MAX_EPOCH_BYTES} bytes ({bytes})",
                    ep.display()
                ),
            ));
        }
        Err(BoundedReadError::Io(error)) => return Err(error),
    };
    if state.epoch == 0 {
        return Ok(None);
    }
    let (len, secs, nanos) = match index_stat_signature(index_path) {
        Ok(signature) => signature,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if len != state.index_len || secs != state.index_mtime_secs || nanos != state.index_mtime_nanos
    {
        return Ok(None);
    }

    let jp = journal_path(index_path);
    let mut journal = match read_bounded_beneath(&jp, MAX_JOURNAL_BYTES) {
        Ok(bytes) => serde_json::from_slice::<ResolveUndoJournal>(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupt resolve-undo journal '{}': {error}", jp.display()),
            )
        })?,
        Err(BoundedReadError::NotFound) => return Ok(None),
        Err(BoundedReadError::TooLarge(bytes)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "resolve-undo journal '{}' exceeds {MAX_JOURNAL_BYTES} bytes ({bytes})",
                    jp.display()
                ),
            ));
        }
        Err(BoundedReadError::Io(error)) => return Err(error),
    };
    if journal.epoch != state.epoch {
        return Ok(None);
    }
    journal
        .records
        .retain(|_, record| record.epoch == state.epoch);
    Ok(Some(journal))
}

fn ensure_matching_git_lock(git_lock: &GitIndexLockGuard, index_path: &Path) -> io::Result<()> {
    let expected_lock = git_lock_path(index_path);
    if git_lock.path() != expected_lock {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "mismatched Git index lock '{}' for index '{}'",
                git_lock.path().display(),
                index_path.display()
            ),
        ));
    }
    Ok(())
}

/// Serialize `index` into canonical on-disk index bytes using a sibling
/// temporary file next to `index_path` without modifying `index_path`.
pub fn serialize_index_to_bytes(index: &Index, index_path: &Path) -> Result<Vec<u8>, GitError> {
    let parent = index_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(GitError::IOError)?;
    let temp = NamedTempFile::new_in(parent).map_err(GitError::IOError)?;
    let temp_path = temp.path().to_path_buf();
    index.save(&temp_path)?;
    let bytes = fs::read(&temp_path).map_err(GitError::IOError)?;
    drop(temp);
    Ok(bytes)
}

/// Directly overwrite `index_path` atomically under already-held
/// [`IndexTxLock`] and [`GitIndexLockGuard`] guards without updating companion
/// `.resolve-undo` or `.index-tx-epoch` sidecars. Intended for rollback fallback
/// when companion sidecars are obstructed or unwritable.
pub fn write_index_atomic_direct_locked(
    _lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index: &Index,
    index_path: &Path,
) -> Result<(), GitError> {
    ensure_matching_git_lock(git_lock, index_path).map_err(GitError::IOError)?;
    let bytes = serialize_index_to_bytes(index, index_path)?;
    write_index_atomic(index_path, &bytes).map_err(GitError::IOError)
}

/// Directly unlink `index_path` under already-held [`IndexTxLock`] and
/// [`GitIndexLockGuard`] guards without updating companion `.resolve-undo` or
/// `.index-tx-epoch` sidecars. Missing files are treated as `Ok(())`. Intended
/// for rollback fallback when companion sidecars are obstructed or unwritable.
pub fn remove_index_file_direct_locked(
    _lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index_path: &Path,
) -> io::Result<()> {
    ensure_matching_git_lock(git_lock, index_path)?;
    match fs::remove_file(index_path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn read_bounded_journal_backup(jp: &Path) -> Option<Vec<u8>> {
    let parent = jp
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = jp.file_name()?;
    let root = crate::utils::beneath::open_root(parent).ok()?;
    let file =
        crate::utils::beneath::open_file_beneath_nonblocking(&root, Path::new(file_name)).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_JOURNAL_BYTES {
        return None;
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    io::Read::take(file, MAX_JOURNAL_BYTES.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_JOURNAL_BYTES {
        return None;
    }
    Some(buf)
}

fn write_index_atomic(index_path: &Path, index_bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;

    let parent = index_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staged = crate::utils::atomic_stream::StreamingAtomicFile::new_in(parent, false)?;
    staged.write_all(index_bytes)?;
    // Apply shared-repository permissions on the staging fd BEFORE atomic
    // rename so a chmod failure never leaves a published index behind, never
    // follows a symlink at `index_path`, and never temporarily widens access.
    crate::utils::shared_perm::adjust_shared_perm_for_index_file(staged.as_file(), index_path)?;
    staged.persist(index_path)
}

/// Error from a locked index publish, distinguishing whether `index_path` was
/// already atomically replaced on disk before the failure occurred.
#[derive(Debug)]
pub enum LockedPublishError {
    /// Failed before replacing `index_path`; the on-disk index is unchanged.
    BeforeReplace(GitError),
    /// `index_path` was already atomically replaced with the new index, and a
    /// subsequent metadata/epoch-sidecar step failed.
    AfterReplace(GitError),
}

impl LockedPublishError {
    pub fn into_inner(self) -> GitError {
        match self {
            Self::BeforeReplace(err) | Self::AfterReplace(err) => err,
        }
    }
}

fn publish_bytes_locked(
    lock: &IndexTxLock,
    index_bytes: &[u8],
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, GitError> {
    publish_bytes_locked_detailed(lock, index_bytes, index_path, updates)
        .map_err(LockedPublishError::into_inner)
}

fn publish_bytes_locked_detailed(
    lock: &IndexTxLock,
    index_bytes: &[u8],
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, LockedPublishError> {
    let git_lock = acquire_git_index_lock(index_path)
        .map_err(|err| LockedPublishError::BeforeReplace(GitError::IOError(err)))?;
    publish_bytes_with_git_lock_locked_detailed(lock, &git_lock, index_bytes, index_path, updates)
}

fn publish_bytes_with_git_lock_locked_detailed(
    _lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index_bytes: &[u8],
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, LockedPublishError> {
    let expected_lock = git_lock_path(index_path);
    if git_lock.path() != expected_lock {
        return Err(LockedPublishError::BeforeReplace(GitError::IOError(
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "mismatched Git index lock '{}' for index '{}'",
                    git_lock.path().display(),
                    index_path.display()
                ),
            ),
        )));
    }
    let prev_epoch = read_epoch_state_locked(index_path).map_or(0, |s| s.epoch);
    // Read existing journal to emit warnings for oversized/corrupt files and
    // drop any records belonging to previous epochs in memory.
    let _prev_journal = read_journal_raw_locked(index_path);
    let jp = journal_path(index_path);
    let prev_journal_bytes = read_bounded_journal_backup(&jp);

    let next_epoch = prev_epoch.saturating_add(1);
    let mut records = BTreeMap::new();
    for item in updates {
        records.insert(
            item.path.clone(),
            ResolveUndoRecord {
                epoch: next_epoch,
                head: item.head.clone(),
                stage0_mode: item.stage0_mode,
                stage0_hash: item.stage0_hash.clone(),
                stage1: item.stage1.clone(),
                stage2: item.stage2.clone(),
                stage3: item.stage3.clone(),
            },
        );
    }
    let next_journal = ResolveUndoJournal {
        epoch: next_epoch,
        records,
    };

    if failpoint_active("before-replace") {
        return Err(LockedPublishError::BeforeReplace(GitError::IOError(
            io::Error::other("LIBRA_TEST_INDEX_TX_FAIL=before-replace failpoint"),
        )));
    }

    // Write the next-epoch journal BEFORE replacing the index so that any
    // crash or failure after the index is replaced always leaves
    // `journal.epoch (next_epoch) != epoch_state.epoch (prev_epoch)` and never
    // exposes stale previous-epoch resolve-undo records (even on filesystems
    // where a same-size rewrite preserves `(len, mtime)`).
    let journal_bytes = serde_json::to_vec(&next_journal).map_err(|err| {
        LockedPublishError::BeforeReplace(GitError::IOError(io::Error::other(err.to_string())))
    })?;
    crate::utils::atomic_write::write_atomic(&jp, &journal_bytes, false)
        .map_err(|err| LockedPublishError::BeforeReplace(GitError::IOError(err)))?;

    if let Err(err) = write_index_atomic(index_path, index_bytes) {
        // Index was not replaced; best-effort restore the previous journal so a
        // pre-replace I/O or permission failure leaves previous undo state intact.
        if let Some(prev_bytes) = prev_journal_bytes {
            let _ = crate::utils::atomic_write::write_atomic(&jp, &prev_bytes, false);
        } else {
            let _ = fs::remove_file(&jp);
        }
        return Err(LockedPublishError::BeforeReplace(GitError::IOError(err)));
    }

    let (index_len, index_mtime_secs, index_mtime_nanos) = index_stat_signature(index_path)
        .map_err(|err| LockedPublishError::AfterReplace(GitError::IOError(err)))?;
    let next_state = EpochState {
        epoch: next_epoch,
        index_len,
        index_mtime_secs,
        index_mtime_nanos,
    };

    if failpoint_active("epoch-file") {
        return Err(LockedPublishError::AfterReplace(GitError::IOError(
            io::Error::other("LIBRA_TEST_INDEX_TX_FAIL=epoch-file failpoint"),
        )));
    }

    let epoch_bytes = serde_json::to_vec(&next_state).map_err(|err| {
        LockedPublishError::AfterReplace(GitError::IOError(io::Error::other(err.to_string())))
    })?;
    crate::utils::atomic_write::write_atomic(&epoch_path(index_path), &epoch_bytes, false)
        .map_err(|err| LockedPublishError::AfterReplace(GitError::IOError(err)))?;

    Ok(next_state)
}

/// Publish an [`Index`] to `index_path` with no new resolve-undo records,
/// bumping the per-index epoch and dropping any previous-epoch records.
pub fn publish(index: &Index, index_path: &Path) -> Result<EpochState, GitError> {
    publish_with_resolve_undo(index, index_path, &[])
}

/// Publish an [`Index`] to `index_path` together with newly captured
/// resolve-undo records (ADR-I1041-04).
pub fn publish_with_resolve_undo(
    index: &Index,
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, GitError> {
    let lock = acquire_lock(index_path).map_err(GitError::IOError)?;
    publish_with_resolve_undo_locked(&lock, index, index_path, updates)
}

/// Publish an [`Index`] to `index_path` under an already-held [`IndexTxLock`],
/// writing the supplied `updates` as the new epoch's resolve-undo records.
pub fn publish_with_resolve_undo_locked(
    lock: &IndexTxLock,
    index: &Index,
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, GitError> {
    publish_with_resolve_undo_locked_detailed(lock, index, index_path, updates)
        .map_err(LockedPublishError::into_inner)
}

/// Like [`publish_with_resolve_undo_locked`], but preserves whether a failure
/// occurred before or after `index_path` was atomically replaced on disk.
pub fn publish_with_resolve_undo_locked_detailed(
    lock: &IndexTxLock,
    index: &Index,
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, LockedPublishError> {
    let git_lock = acquire_git_index_lock(index_path)
        .map_err(|err| LockedPublishError::BeforeReplace(GitError::IOError(err)))?;
    publish_with_git_lock_locked_detailed(lock, &git_lock, index, index_path, updates)
}

/// Like [`publish_with_resolve_undo_locked_detailed`], for callers that already
/// hold both [`IndexTxLock`] and [`GitIndexLockGuard`] (in that strict order)
/// across a wider verification or transaction boundary.
pub fn publish_with_git_lock_locked_detailed(
    lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index: &Index,
    index_path: &Path,
    updates: &[PendingResolveUndo],
) -> Result<EpochState, LockedPublishError> {
    let index_bytes =
        serialize_index_to_bytes(index, index_path).map_err(LockedPublishError::BeforeReplace)?;
    publish_bytes_with_git_lock_locked_detailed(lock, git_lock, &index_bytes, index_path, updates)
}

/// Publish pre-serialized index bytes under already-held [`IndexTxLock`] and
/// [`GitIndexLockGuard`] guards.
pub fn publish_raw_bytes_with_git_lock_locked(
    lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index_bytes: &[u8],
    index_path: &Path,
) -> Result<EpochState, GitError> {
    publish_bytes_with_git_lock_locked_detailed(lock, git_lock, index_bytes, index_path, &[])
        .map_err(LockedPublishError::into_inner)
}

/// Publish pre-serialized index bytes to `index_path` under the same epoch lock.
pub fn publish_raw_bytes(index_bytes: &[u8], index_path: &Path) -> Result<EpochState, GitError> {
    let lock = acquire_lock(index_path).map_err(GitError::IOError)?;
    publish_bytes_locked(&lock, index_bytes, index_path, &[])
}

/// Atomically write an [`Index`] to an explicit external `--index-file` path
/// without creating `.index-tx.*` sidecars next to the caller's custom file.
pub fn write_external_index(
    index: &Index,
    target_path: &Path,
    #[cfg(unix)] unix_mode: Option<u32>,
) -> io::Result<()> {
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = NamedTempFile::new_in(parent)?;
    let temp_path = temp.path().to_path_buf();
    index
        .save(&temp_path)
        .map_err(|err| io::Error::other(err.to_string()))?;
    #[cfg(unix)]
    if let Some(mode) = unix_mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(mode))?;
    }
    temp.persist(target_path)
        .map(|_| ())
        .map_err(|err| err.error)
}

/// Remove `index_path` while the caller already holds [`IndexTxLock`] and
/// [`GitIndexLockGuard`], bumping the epoch and clearing the resolve-undo
/// journal. Missing index file is treated as success.
pub fn remove_index_with_git_lock_locked(
    _lock: &IndexTxLock,
    git_lock: &GitIndexLockGuard,
    index_path: &Path,
) -> Result<EpochState, GitError> {
    let expected_lock = git_lock_path(index_path);
    if git_lock.path() != expected_lock {
        return Err(GitError::IOError(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "mismatched Git index lock '{}' for index '{}'",
                git_lock.path().display(),
                index_path.display()
            ),
        )));
    }
    let prev_epoch = read_epoch_state_locked(index_path).map_or(0, |s| s.epoch);

    match fs::remove_file(index_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(GitError::IOError(err)),
    }

    let next_epoch = prev_epoch.saturating_add(1);
    let empty_journal = ResolveUndoJournal {
        epoch: next_epoch,
        records: BTreeMap::new(),
    };
    let next_state = EpochState {
        epoch: next_epoch,
        index_len: 0,
        index_mtime_secs: 0,
        index_mtime_nanos: 0,
    };

    let journal_bytes = serde_json::to_vec(&empty_journal)
        .map_err(|err| GitError::IOError(io::Error::other(err.to_string())))?;
    crate::utils::atomic_write::write_atomic(&journal_path(index_path), &journal_bytes, false)
        .map_err(GitError::IOError)?;

    let epoch_bytes = serde_json::to_vec(&next_state)
        .map_err(|err| GitError::IOError(io::Error::other(err.to_string())))?;
    crate::utils::atomic_write::write_atomic(&epoch_path(index_path), &epoch_bytes, false)
        .map_err(GitError::IOError)?;

    Ok(next_state)
}

/// Remove `index_path` while the caller already holds [`IndexTxLock`],
/// acquiring `<index>.lock`, bumping the epoch, and clearing the resolve-undo
/// journal. Missing index file is treated as success.
pub fn remove_index_locked(lock: &IndexTxLock, index_path: &Path) -> Result<EpochState, GitError> {
    let git_lock = acquire_git_index_lock(index_path).map_err(GitError::IOError)?;
    remove_index_with_git_lock_locked(lock, &git_lock, index_path)
}

/// Remove `index_path` under the same epoch lock, bumping the epoch and
/// clearing the resolve-undo journal (ADR-I1041-04 item 6). Missing index file
/// is treated as success.
pub fn remove_index(index_path: &Path) -> Result<EpochState, GitError> {
    let lock = acquire_lock(index_path).map_err(GitError::IOError)?;
    let next_state = remove_index_locked(&lock, index_path)?;
    drop(lock);
    Ok(next_state)
}

/// Maximum index file size accepted by [`load_index_nofollow_bounded`] (512 MiB).
pub const MAX_INDEX_LOAD_BYTES: u64 = 512 * 1024 * 1024;

/// Failure reasons from [`load_index_nofollow_bounded`] and
/// [`load_index_from_open_file_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeIndexLoadError {
    /// Target path is a symbolic link or Windows reparse point.
    Symlink,
    /// Target path exists but is not a regular file (e.g. directory or FIFO).
    NotRegularFile,
    /// Target file exceeds [`MAX_INDEX_LOAD_BYTES`].
    TooLarge { limit: u64 },
    /// Underlying I/O or platform-support failure.
    Io(String),
    /// Index parser rejected the file contents.
    Parse(String),
}

impl std::fmt::Display for SafeIndexLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Symlink => write!(f, "symbolic-link index file is not supported"),
            Self::NotRegularFile => write!(f, "index path is not a regular file"),
            Self::TooLarge { limit } => {
                write!(f, "index file exceeds maximum size limit ({limit} bytes)")
            }
            Self::Io(detail) | Self::Parse(detail) => write!(f, "{detail}"),
        }
    }
}

/// Load a Git index directly from an already-opened regular-file handle without
/// ever reopening the original path, enforcing [`MAX_INDEX_LOAD_BYTES`].
pub fn load_index_from_open_file_bounded(file: &mut fs::File) -> Result<Index, SafeIndexLoadError> {
    let meta = file
        .metadata()
        .map_err(|err| SafeIndexLoadError::Io(err.to_string()))?;
    if !meta.is_file() {
        return Err(SafeIndexLoadError::NotRegularFile);
    }
    if meta.len() > MAX_INDEX_LOAD_BYTES {
        return Err(SafeIndexLoadError::TooLarge {
            limit: MAX_INDEX_LOAD_BYTES,
        });
    }

    let mut tmp = tempfile::Builder::new()
        .prefix(".libra-idx-load-")
        .tempfile()
        .map_err(|err| SafeIndexLoadError::Io(err.to_string()))?;
    let copied = io::copy(
        &mut file.take(MAX_INDEX_LOAD_BYTES.saturating_add(1)),
        &mut tmp,
    )
    .map_err(|err| SafeIndexLoadError::Io(err.to_string()))?;
    if copied > MAX_INDEX_LOAD_BYTES {
        return Err(SafeIndexLoadError::TooLarge {
            limit: MAX_INDEX_LOAD_BYTES,
        });
    }
    use std::io::Write as _;
    tmp.flush()
        .map_err(|err| SafeIndexLoadError::Io(err.to_string()))?;

    Index::load(tmp.path()).map_err(|err| SafeIndexLoadError::Parse(err.to_string()))
}

/// Open `index_file` without following symbolic links or Windows reparse
/// points, validate that the opened handle refers to a regular file within
/// [`MAX_INDEX_LOAD_BYTES`], and parse it without reopening `index_file` by
/// path. Returns an empty [`Index`] only when `index_file` genuinely does not
/// exist (`ErrorKind::NotFound`).
pub fn load_index_nofollow_bounded(index_file: &Path) -> Result<Index, SafeIndexLoadError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(index_file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Index::new()),
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(SafeIndexLoadError::Symlink);
            }
            Err(err) => return Err(SafeIndexLoadError::Io(err.to_string())),
        };
        load_index_from_open_file_bounded(&mut file)
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(index_file)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Index::new()),
            Err(err) => return Err(SafeIndexLoadError::Io(err.to_string())),
        };
        let meta = file
            .metadata()
            .map_err(|err| SafeIndexLoadError::Io(err.to_string()))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(SafeIndexLoadError::Symlink);
        }
        if !meta.is_file() {
            return Err(SafeIndexLoadError::NotRegularFile);
        }
        load_index_from_open_file_bounded(&mut file)
    }

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = index_file;
        Err(SafeIndexLoadError::Io(
            "safe no-follow index loading is unsupported on this platform".to_string(),
        ))
    }
}
