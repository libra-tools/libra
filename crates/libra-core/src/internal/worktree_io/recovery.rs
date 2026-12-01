//! Durable, backup-first, atomic no-replace crash-recovery protocol for
//! `libra reset --hard` (ADR-WC-02 / WC-11a).
//!
//! Each `reset --hard` persists an fsynced manifest under
//! `<gitdir>/info/reset-recovery/<uuid>.json` and quarantined backups under
//! `<gitdir>/info/reset-recovery/<uuid>/backups/`. Backups are never deleted
//! automatically — only after explicit per-UUID, per-path confirmation.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{
    internal::{
        db::get_db_conn_instance_for_path,
        operation::{JournalEntry, OperationStatusV2, OperationStoreV2, PinnedRequestScope},
        workspace::RepoIdentity,
    },
    utils::{
        beneath::{EntryKind, entry_identity_beneath, identity_for_file},
        client_storage::ClientStorage,
        util::DATABASE,
    },
};

pub const RESET_RECOVERY_DIR: &str = "reset-recovery";
pub const RESET_RECOVERY_MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ResetRecoveryPhase {
    Intent,
    BackedUp,
    Installed,
    Committed,
    RolledBack,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceRecoveryOutcome {
    Pending,
    BackedUp,
    Installed,
    Committed,
    RolledBack,
    Unreconciled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePhysicalIdentity {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mode: u32,
    pub kind: EntryKind,
    pub sha256: Option<String>,
    pub symlink_target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetResourceRecord {
    pub path: String,
    pub backup_rel_path: Option<String>,
    pub pre_existed: bool,
    pub pre_identity: Option<FilePhysicalIdentity>,
    pub target_blob_oid: Option<String>,
    pub target_mode: Option<u32>,
    pub installed_identity: Option<FilePhysicalIdentity>,
    pub outcome: ResourceRecoveryOutcome,
    pub conflict_detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexBackupRecord {
    pub existed: bool,
    pub backup_rel_path: Option<String>,
    pub pre_identity: Option<FilePhysicalIdentity>,
    pub post_identity: Option<FilePhysicalIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovedEmptyDirRecord {
    pub path: String,
    pub unix_mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetRecoveryManifest {
    pub version: u32,
    pub op_uuid: String,
    pub outer_op_id: Option<String>,
    pub workspace_id: String,
    pub phase: ResetRecoveryPhase,
    pub external_ref_conflict: bool,
    pub ref_kind: String,
    pub branch_name: Option<String>,
    pub old_oid: String,
    pub target_oid: String,
    pub target_ref_str: String,
    pub index_backup: IndexBackupRecord,
    pub resources: Vec<ResetResourceRecord>,
    #[serde(default)]
    pub removed_empty_dirs: Vec<RemovedEmptyDirRecord>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcomeKind {
    Committed,
    RolledBack,
}

#[derive(Debug, Clone)]
pub struct RecoveryReport {
    pub op_uuid: String,
    pub outcome: RecoveryOutcomeKind,
    pub manifest_path: PathBuf,
    pub unreconciled_paths: Vec<String>,
    pub backups_preserved: usize,
    pub outer_op_converged: bool,
}

#[derive(Debug, Error)]
pub enum ResetRecoveryError {
    #[error("reset recovery I/O failed: {0}")]
    Io(String),
    #[error("reset recovery manifest '{path}' is corrupt: {detail}")]
    CorruptManifest { path: PathBuf, detail: String },
    #[error("atomic no-replace worktree rename is not supported on this platform: {0}")]
    Unsupported(String),
    #[error(
        "reset recovery '{op_uuid}' already committed to {expected_oid}, but ref moved externally to {actual_oid}; preserving current ref and backups at '{}'",
        manifest_path.display()
    )]
    ExternalRefConflict {
        op_uuid: String,
        expected_oid: String,
        actual_oid: String,
        manifest_path: PathBuf,
    },
    #[error("reset recovery '{0}' was not found")]
    NotFound(String),
    #[error("invalid backup confirmation path '{0}'")]
    InvalidPath(String),
    #[error("reset recovery storage error: {0}")]
    Storage(String),
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn recovery_dir(gitdir: &Path) -> PathBuf {
    gitdir.join("info").join(RESET_RECOVERY_DIR)
}

pub fn manifest_path(gitdir: &Path, op_uuid: &str) -> PathBuf {
    recovery_dir(gitdir).join(format!("{op_uuid}.json"))
}

pub fn backups_dir(gitdir: &Path, op_uuid: &str) -> PathBuf {
    recovery_dir(gitdir).join(op_uuid).join("backups")
}

pub fn reset_commit_journal_id(op_uuid: &str) -> String {
    format!("reset-hard-commit:{op_uuid}")
}

/// Debug-only test seam for `WC-11a` / `WC-11b` (`LIBRA_TEST=1` +
/// `LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD=1`). Compiled out of release builds.
#[cfg(debug_assertions)]
pub fn recovery_guard_bypassed_for_test() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD").is_ok_and(|value| value == "1")
}

#[cfg(not(debug_assertions))]
pub fn recovery_guard_bypassed_for_test() -> bool {
    false
}

/// Debug-only test failpoint check (`LIBRA_TEST=1` + `LIBRA_TEST_RESET_FAILPOINT=<stage>`).
/// Compiled out of release builds.
#[cfg(debug_assertions)]
pub fn check_reset_failpoint(stage: &str) -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_RESET_FAILPOINT").is_ok_and(|value| value == stage)
}

#[cfg(not(debug_assertions))]
pub fn check_reset_failpoint(_stage: &str) -> bool {
    false
}

/// Whether `manifest` represents an unfinished recovery that must block
/// subsequent mutating commands and `status`.
pub fn is_manifest_incomplete(manifest: &ResetRecoveryManifest) -> bool {
    !matches!(
        manifest.phase,
        ResetRecoveryPhase::Committed | ResetRecoveryPhase::RolledBack
    ) || (manifest.phase == ResetRecoveryPhase::Committed && manifest.external_ref_conflict)
}

/// Fsync a directory on Unix (best-effort no-op on non-Unix where directory
/// handles cannot be fsynced).
pub fn fsync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let file = File::open(dir)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Atomic no-replace rename: moves `src` to `dst` ONLY if `dst` does not exist.
/// Returns `io::ErrorKind::AlreadyExists` if `dst` exists and
/// `io::ErrorKind::Unsupported` if the OS/filesystem does not support atomic
/// no-replace rename.
pub fn atomic_rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in src path"))?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in dst path"))?;
        // SAFETY: `SYS_renameat2` with `AT_FDCWD`, valid NUL-terminated C paths,
        // and `RENAME_NOREPLACE` performs an atomic no-replace rename in the kernel.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                src_c.as_ptr(),
                libc::AT_FDCWD,
                dst_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if ret == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EEXIST) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination '{}' already exists", dst.display()),
            )),
            Some(libc::ENOSYS | libc::EINVAL) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("renameat2(RENAME_NOREPLACE) unsupported: {err}"),
            )),
            _ => Err(err),
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        unsafe extern "C" {
            fn renamex_np(
                from: *const libc::c_char,
                to: *const libc::c_char,
                flags: libc::c_uint,
            ) -> libc::c_int;
        }
        const RENAME_EXCL: libc::c_uint = 0x0000_0004;

        let src_c = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in src path"))?;
        let dst_c = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in dst path"))?;
        // SAFETY: valid NUL-terminated paths passed to macOS `renamex_np`.
        let ret = unsafe { renamex_np(src_c.as_ptr(), dst_c.as_ptr(), RENAME_EXCL) };
        if ret == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EEXIST) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination '{}' already exists", dst.display()),
            )),
            Some(libc::ENOTSUP | libc::EINVAL | libc::ENOSYS) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("renamex_np(RENAME_EXCL) unsupported: {err}"),
            )),
            _ => Err(err),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (src, dst);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace rename is not implemented for this platform",
        ))
    }
}

/// Probe `dir` to verify the platform and filesystem support atomic no-replace
/// rename before mutating any worktree state.
pub fn check_atomic_noreplace_supported(dir: &Path) -> Result<(), ResetRecoveryError> {
    fs::create_dir_all(dir)
        .map_err(|e| ResetRecoveryError::Io(format!("create {}: {e}", dir.display())))?;
    let probe_id = uuid::Uuid::new_v4();
    let src = dir.join(format!(".noreplace-probe-src-{probe_id}"));
    let dst = dir.join(format!(".noreplace-probe-dst-{probe_id}"));
    File::create(&src)
        .map_err(|e| ResetRecoveryError::Io(format!("create probe {}: {e}", src.display())))?;
    let result = atomic_rename_noreplace(&src, &dst);
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&dst);
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::Unsupported => {
            Err(ResetRecoveryError::Unsupported(err.to_string()))
        }
        Err(err) => Err(ResetRecoveryError::Io(format!(
            "atomic no-replace probe failed in {}: {err}",
            dir.display()
        ))),
    }
}

/// Atomically write `bytes` to `path` via sibling temp file + fsync + rename +
/// parent-dir fsync.
pub fn write_file_atomic_fsync(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path '{}' has no parent directory", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recovery"),
        uuid::Uuid::new_v4()
    ));
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    fsync_dir(parent)?;
    Ok(())
}

pub fn write_manifest_atomic_fsync(
    gitdir: &Path,
    manifest: &ResetRecoveryManifest,
) -> Result<PathBuf, ResetRecoveryError> {
    let dir = recovery_dir(gitdir);
    fs::create_dir_all(&dir)
        .map_err(|e| ResetRecoveryError::Io(format!("create {}: {e}", dir.display())))?;
    let path = manifest_path(gitdir, &manifest.op_uuid);
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| ResetRecoveryError::Io(format!("serialize manifest: {e}")))?;
    write_file_atomic_fsync(&path, &bytes)
        .map_err(|e| ResetRecoveryError::Io(format!("write manifest {}: {e}", path.display())))?;
    Ok(path)
}

pub fn read_manifest(path: &Path) -> Result<ResetRecoveryManifest, ResetRecoveryError> {
    let bytes = fs::read(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            ResetRecoveryError::NotFound(path.display().to_string())
        } else {
            ResetRecoveryError::Io(format!("read manifest {}: {err}", path.display()))
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|err| ResetRecoveryError::CorruptManifest {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })
}

pub fn list_manifests(
    gitdir: &Path,
) -> Result<Vec<(PathBuf, ResetRecoveryManifest)>, ResetRecoveryError> {
    let dir = recovery_dir(gitdir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(ResetRecoveryError::Io(format!(
                "read recovery directory {}: {err}",
                dir.display()
            )));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            ResetRecoveryError::Io(format!(
                "iterate recovery directory {}: {err}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
        {
            paths.push(path);
        }
    }
    paths.sort();
    let mut manifests = Vec::with_capacity(paths.len());
    for path in paths {
        let manifest = read_manifest(&path)?;
        manifests.push((path, manifest));
    }
    Ok(manifests)
}

/// Return the first incomplete reset-recovery `(op_uuid, manifest_path)` under
/// `gitdir`, if any. Corrupt manifests fail closed.
pub fn find_incomplete_reset_recovery(
    gitdir: &Path,
) -> Result<Option<(String, PathBuf)>, ResetRecoveryError> {
    for (path, manifest) in list_manifests(gitdir)? {
        if is_manifest_incomplete(&manifest) {
            return Ok(Some((manifest.op_uuid, path)));
        }
    }
    Ok(None)
}

/// Check whether `gitdir` has any incomplete `reset --hard` recovery manifest.
pub fn has_incomplete_reset_recovery(gitdir: &Path) -> Result<bool, ResetRecoveryError> {
    Ok(find_incomplete_reset_recovery(gitdir)?.is_some())
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn identity_from_metadata(
    full_path: &Path,
    metadata: &fs::Metadata,
    key_dev: u64,
    key_ino: u64,
    kind: EntryKind,
) -> io::Result<FilePhysicalIdentity> {
    #[cfg(unix)]
    let (nlink, mode) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.nlink(), metadata.mode())
    };
    #[cfg(not(unix))]
    let (nlink, mode) = (
        1u64,
        if metadata.permissions().readonly() {
            0o444u32
        } else {
            0o644u32
        },
    );

    let (sha256, symlink_target) = match kind {
        EntryKind::File => (Some(sha256_file(full_path)?), None),
        EntryKind::Symlink => {
            let target = fs::read_link(full_path)?;
            let target_s = target.to_string_lossy().into_owned();
            (Some(sha256_bytes(target_s.as_bytes())), Some(target_s))
        }
        EntryKind::Directory | EntryKind::Other => (None, None),
    };

    Ok(FilePhysicalIdentity {
        dev: key_dev,
        ino: key_ino,
        nlink,
        mode,
        kind,
        sha256,
        symlink_target,
    })
}

/// Capture physical identity (`dev`/`ino`/`nlink`/`mode`/kind/SHA-256) of a
/// worktree-relative path without following symlinks, reusing
/// `entry_identity_beneath`.
pub fn capture_physical_identity(
    root: &Path,
    rel_path: &Path,
) -> io::Result<Option<FilePhysicalIdentity>> {
    let root_file = File::open(root)?;
    let beneath_id = match entry_identity_beneath(&root_file, rel_path) {
        Ok(id) => id,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let full_path = root.join(rel_path);
    let metadata = match fs::symlink_metadata(&full_path) {
        Ok(meta) => meta,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) => return Err(err),
    };
    let ino = u128::from_le_bytes(beneath_id.key.file_id) as u64;
    Ok(Some(identity_from_metadata(
        &full_path,
        &metadata,
        beneath_id.key.volume,
        ino,
        beneath_id.kind,
    )?))
}

/// Capture physical identity of an arbitrary file path (e.g. `<gitdir>/index`).
pub fn capture_file_identity(full_path: &Path) -> io::Result<Option<FilePhysicalIdentity>> {
    let metadata = match fs::symlink_metadata(full_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let kind = if metadata.file_type().is_symlink() {
        EntryKind::Symlink
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else if metadata.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let (dev, ino) = if kind == EntryKind::File {
        let file = File::open(full_path)?;
        let id = identity_for_file(&file)?;
        (id.key.volume, u128::from_le_bytes(id.key.file_id) as u64)
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        }
        #[cfg(not(unix))]
        {
            (0, 0)
        }
    };
    Ok(Some(identity_from_metadata(
        full_path, &metadata, dev, ino, kind,
    )?))
}

/// Copy `src` to `dst` via sibling temp + fsync + atomic no-replace rename +
/// parent-dir fsync.
pub fn copy_file_noreplace_fsync(src: &Path, dst: &Path) -> io::Result<()> {
    let parent = dst.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("backup destination '{}' has no parent", dst.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".copy-tmp-{}", uuid::Uuid::new_v4()));
    let mut reader = File::open(src)?;
    let mut writer = File::create(&tmp)?;
    io::copy(&mut reader, &mut writer)?;
    writer.sync_all()?;
    drop(writer);
    #[cfg(unix)]
    {
        if let Ok(meta) = fs::symlink_metadata(src) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
    }
    if let Err(err) = atomic_rename_noreplace(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    fsync_dir(parent)?;
    Ok(())
}

/// Quarantine `src` to `dst` using atomic no-replace rename when on the same
/// filesystem (preserving the inode so any open FD follows the quarantined
/// backup), falling back to copy+fsync+no-replace only on cross-device `EXDEV`.
/// Returns `Ok(true)` if moved in-place via rename, `Ok(false)` on cross-device
/// copy.
pub fn quarantine_entry_noreplace_fsync(src: &Path, dst: &Path) -> io::Result<bool> {
    let dst_parent = dst.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("quarantine destination '{}' has no parent", dst.display()),
        )
    })?;
    fs::create_dir_all(dst_parent)?;
    match atomic_rename_noreplace(src, dst) {
        Ok(()) => {
            if let Ok(meta) = fs::symlink_metadata(dst)
                && meta.is_file()
                && !meta.file_type().is_symlink()
                && let Ok(file) = File::open(dst)
            {
                let _ = file.sync_all();
            }
            if let Some(src_parent) = src.parent() {
                fsync_dir(src_parent)?;
            }
            fsync_dir(dst_parent)?;
            Ok(true)
        }
        Err(err) if is_cross_device_error(&err) => {
            copy_file_noreplace_fsync(src, dst)?;
            fs::remove_file(src)?;
            if let Some(src_parent) = src.parent() {
                fsync_dir(src_parent)?;
            }
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

fn is_cross_device_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

/// File permission mode when installing a worktree file via atomic no-replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallFileMode {
    /// Apply Git/FM-02 creation mode (`0o777` if executable else `0o666`)
    /// subject to the process `umask`.
    Umask { executable: bool },
    /// Apply an exact Unix permission mode (used when restoring backups).
    Exact(u32),
}

/// Stage `bytes` into a sibling temp file, apply `mode`, fsync, atomically
/// install at `full_path` with no-replace, and fsync the parent directory.
pub fn install_bytes_noreplace_fsync(
    full_path: &Path,
    bytes: &[u8],
    mode: InstallFileMode,
) -> io::Result<()> {
    let parent = full_path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("target path '{}' has no parent", full_path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".libra-reset-stage-{}", uuid::Uuid::new_v4()));
    let mut writer = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let create_mode = match mode {
                InstallFileMode::Umask { executable: true } => 0o777,
                InstallFileMode::Umask { executable: false } => 0o666,
                InstallFileMode::Exact(m) => m & 0o7777,
            };
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(create_mode)
                .open(&tmp)?
        }
        #[cfg(not(unix))]
        {
            let _ = mode;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)?
        }
    };
    writer.write_all(bytes)?;
    #[cfg(unix)]
    if let InstallFileMode::Exact(unix_mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        writer.set_permissions(fs::Permissions::from_mode(unix_mode & 0o7777))?;
    }
    writer.sync_all()?;
    drop(writer);
    if let Err(err) = atomic_rename_noreplace(&tmp, full_path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    fsync_dir(parent)?;
    Ok(())
}

/// Explicitly delete one quarantined backup belonging to `op_uuid` after user
/// confirmation (`libra reset --recover <uuid> --confirm <path>`).
pub fn confirm_delete_backup(
    gitdir: &Path,
    op_uuid: &str,
    rel_path: &str,
) -> Result<PathBuf, ResetRecoveryError> {
    if rel_path.is_empty()
        || rel_path.contains('*')
        || rel_path.contains('?')
        || rel_path.contains("..")
        || Path::new(rel_path).is_absolute()
    {
        return Err(ResetRecoveryError::InvalidPath(rel_path.to_string()));
    }
    let mpath = manifest_path(gitdir, op_uuid);
    let manifest = read_manifest(&mpath)?;
    let bdir = backups_dir(gitdir, op_uuid);

    let backup_rel = if rel_path == ".libra/index" || rel_path == "index" {
        manifest.index_backup.backup_rel_path.clone()
    } else {
        manifest
            .resources
            .iter()
            .find(|r| r.path == rel_path)
            .and_then(|r| r.backup_rel_path.clone())
    };
    let Some(backup_rel) = backup_rel else {
        return Err(ResetRecoveryError::NotFound(format!(
            "no backup for '{rel_path}' in reset recovery '{op_uuid}'"
        )));
    };
    let backup_path = bdir.join(&backup_rel);
    match fs::symlink_metadata(&backup_path) {
        Ok(_) => {
            fs::remove_file(&backup_path).map_err(|err| {
                ResetRecoveryError::Io(format!(
                    "remove confirmed backup {}: {err}",
                    backup_path.display()
                ))
            })?;
            let _ = fsync_dir(&bdir);
            Ok(backup_path)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(ResetRecoveryError::NotFound(
            format!("backup '{}' already removed", backup_path.display()),
        )),
        Err(err) => Err(ResetRecoveryError::Io(format!(
            "inspect backup {}: {err}",
            backup_path.display()
        ))),
    }
}

async fn open_operation_store(
    scope: &PinnedRequestScope,
) -> Result<OperationStoreV2, ResetRecoveryError> {
    let objects = ClientStorage::try_init_local(scope.storage.join("objects"))
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
    let backend = crate::storage::runtime::detect_repo_backend(&scope.storage)
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            // Repair and close the writable handle FIRST so subsequent strict
            // read-only opens (`config_store` / `git_store`) observe a clean
            // consistent redb header after an unclean SIGKILL.
            let repair_handle =
                crate::storage::runtime::open_git_state_store_read_write(&scope.storage)
                    .await
                    .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            drop(repair_handle);
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(&scope.storage)
                    .await
                    .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            let repo_id = RepoIdentity::resolve_with_store(&*config_store)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?
                .as_str()
                .to_string();
            drop(config_store);
            let state_store =
                crate::storage::runtime::open_git_state_store_read_write(&scope.storage)
                    .await
                    .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            Ok(OperationStoreV2::new_for_repo_with_store(
                &repo_id,
                state_store,
                objects,
            ))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = scope.storage.join(DATABASE);
            let db = get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            let repo_id = RepoIdentity::resolve(&db)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?
                .as_str()
                .to_string();
            Ok(OperationStoreV2::new_for_repo(&repo_id, db, objects))
        }
    }
}

/// Resolve the repository id for `scope` (both Redb and SQLite).
pub async fn resolve_repo_id_for_scope(
    scope: &PinnedRequestScope,
) -> Result<String, ResetRecoveryError> {
    let backend = crate::storage::runtime::detect_repo_backend(&scope.storage)
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(&scope.storage)
                    .await
                    .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            Ok(RepoIdentity::resolve_with_store(&*config_store)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?
                .as_str()
                .to_string())
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = scope.storage.join(DATABASE);
            let db = get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
            Ok(RepoIdentity::resolve(&db)
                .await
                .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?
                .as_str()
                .to_string())
        }
    }
}

/// Query `operation_journal` for the authoritative commit receipt
/// `reset-hard-commit:<op_uuid>`.
pub async fn check_commit_journal_receipt(
    scope: &PinnedRequestScope,
    op_uuid: &str,
) -> Result<Option<JournalEntry>, ResetRecoveryError> {
    let store = open_operation_store(scope).await?;
    let journal_id = reset_commit_journal_id(op_uuid);
    store
        .read_journal_by_id(&journal_id)
        .await
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))
}

/// Converge a still-`Running` outer operation row to a terminal status so
/// `libra op doctor` reports no leftover `unfinished-journal` after crash
/// recovery completes.
pub async fn converge_outer_operation_status(
    scope: &PinnedRequestScope,
    outer_op_id: &str,
    target_status: OperationStatusV2,
) -> Result<bool, ResetRecoveryError> {
    let store = open_operation_store(scope).await?;
    let Some(existing) = store
        .load_operation(outer_op_id)
        .await
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?
    else {
        return Ok(false);
    };
    if existing.status != OperationStatusV2::Running {
        return Ok(false);
    }
    store
        .update_operation_status(outer_op_id, target_status)
        .await
        .map_err(|err| ResetRecoveryError::Storage(err.to_string()))?;
    Ok(true)
}
