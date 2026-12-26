//! Fail-fast exclusion for one pinned physical worktree.
//!
//! The private gitdir is the existing trusted metadata boundary. We pin its
//! no-follow `info` directory and reject a changed parent before returning;
//! this is not an atomic guarantee against arbitrary ancestor replacement.
//! Other writers must not replace the directory or the persistent lock file.

use std::{
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io,
    path::Path,
};

use super::{OperationError, PinnedRequestScope};
use crate::utils::beneath::entry_identity_beneath;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LeaseFilePermissions {
    Umask,
    Add(u32),
    Exact(u32),
}

impl LeaseFilePermissions {
    pub(super) fn from_shared_repository(value: Option<&str>) -> Result<Self, OperationError> {
        let Some(value) = value else {
            return Ok(Self::Umask);
        };
        match crate::utils::shared_perm::SharedMode::parse(value) {
            Ok(crate::utils::shared_perm::SharedMode::Umask) => Ok(Self::Umask),
            Ok(crate::utils::shared_perm::SharedMode::Group) => Ok(Self::Add(0o660)),
            Ok(crate::utils::shared_perm::SharedMode::All) => Ok(Self::Add(0o664)),
            Ok(crate::utils::shared_perm::SharedMode::Numeric { bits, .. }) => {
                Ok(Self::Exact(bits & 0o666))
            }
            Err(_) => Err(invalid_shared_repository(value)),
        }
    }

    fn creation_mode(self) -> u32 {
        0o666
    }

    fn adjusted_mode(self, current: u32) -> Option<u32> {
        match self {
            Self::Umask => None,
            Self::Add(bits) => Some(current | bits),
            Self::Exact(bits) => Some(bits),
        }
    }

    #[cfg(unix)]
    fn apply(self, file: &File, path: &Path) -> Result<(), OperationError> {
        use std::os::unix::fs::PermissionsExt;

        let metadata = file
            .metadata()
            .map_err(|error| storage_error("inspect permissions for", path, error))?;
        let current = metadata.permissions().mode() & 0o777;
        let Some(adjusted) = self.adjusted_mode(current) else {
            return Ok(());
        };
        if adjusted == current {
            return Ok(());
        }
        file.set_permissions(fs::Permissions::from_mode(adjusted))
            .map_err(|error| storage_error("apply shared permissions to", path, error))
    }

    #[cfg(not(unix))]
    fn apply(self, _file: &File, _path: &Path) -> Result<(), OperationError> {
        let _ = self.adjusted_mode(0);
        Ok(())
    }
}

fn invalid_shared_repository(value: &str) -> OperationError {
    OperationError::Storage(format!(
        "invalid core.sharedRepository value '{value}' while preparing the operation scope lease; use umask, group, all, false, or a four-digit octal mode"
    ))
}

pub struct ScopeLease {
    // Closing the independently opened file releases its lock on every platform.
    _file: File,
    _parent: File,
}

const DETACHED_MARKER: &str = "detached_from_registry";

#[derive(Clone, Copy)]
struct WorktreeLeaseCheckOptions {
    allow_detached: bool,
    bypass_reset_recovery_gate: bool,
}

fn check_worktree_lease_gates(
    gitdir: &Path,
    options: WorktreeLeaseCheckOptions,
) -> Result<(), OperationError> {
    if !options.allow_detached {
        let marker = gitdir.join(DETACHED_MARKER);
        match fs::symlink_metadata(&marker) {
            Ok(_) => {
                return Err(OperationError::WorktreeDetached {
                    gitdir: gitdir.to_path_buf(),
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(OperationError::Storage(format!(
                    "cannot inspect worktree lifecycle marker '{}': {err}",
                    marker.display()
                )));
            }
        }
    }
    if !options.bypass_reset_recovery_gate
        && !crate::internal::worktree_io::recovery::recovery_guard_bypassed_for_test()
    {
        match crate::internal::worktree_io::recovery::find_incomplete_reset_recovery(gitdir) {
            Ok(Some((op_id, manifest_path))) => {
                return Err(OperationError::ResetRecoveryPending {
                    op_id,
                    manifest_path,
                });
            }
            Ok(None) => {}
            Err(err) => {
                return Err(OperationError::Storage(format!(
                    "failed to inspect reset recovery state in '{}': {err}",
                    gitdir.display()
                )));
            }
        }
    }
    Ok(())
}

impl ScopeLease {
    pub async fn acquire(
        scope: &PinnedRequestScope,
        repo_id: &str,
    ) -> Result<Self, OperationError> {
        Self::acquire_with_permissions(scope, repo_id, LeaseFilePermissions::Umask).await
    }

    /// Acquire the worktree [`ScopeLease`] for `reset --recover` / crash
    /// recovery: non-blocking `try_lock`, skips the incomplete-recovery refusal
    /// check, and keeps the lock-held `DETACHED_MARKER` check (ADR-WC-02).
    pub async fn acquire_for_reset_recovery(
        scope: &PinnedRequestScope,
        repo_id: &str,
    ) -> Result<Self, OperationError> {
        Self::acquire_with_permissions_mode(
            scope,
            repo_id,
            LeaseFilePermissions::Umask,
            false,
            WorktreeLeaseCheckOptions {
                allow_detached: false,
                bypass_reset_recovery_gate: true,
            },
        )
        .await
    }

    /// Acquire the target worktree [`ScopeLease`] for `worktree remove` /
    /// `worktree move` with identity-aware handoff (ADR-WC-02): if the current
    /// task already holds the lease for the exact canonical `scope.gitdir`,
    /// re-runs the lock-held gates and returns `Ok(None)` without self-conflict.
    pub async fn acquire_for_worktree_lifecycle(
        scope: &PinnedRequestScope,
        repo_id: &str,
        allow_detached: bool,
    ) -> Result<Option<Self>, OperationError> {
        let options = WorktreeLeaseCheckOptions {
            allow_detached,
            bypass_reset_recovery_gate: false,
        };
        if super::held_worktree_scope_lease_matches(&scope.gitdir) {
            check_worktree_lease_gates(&scope.gitdir, options)?;
            return Ok(None);
        }
        Self::acquire_with_permissions_mode(
            scope,
            repo_id,
            LeaseFilePermissions::Umask,
            false,
            options,
        )
        .await
        .map(Some)
    }

    pub(super) async fn acquire_with_permissions(
        scope: &PinnedRequestScope,
        repo_id: &str,
        permissions: LeaseFilePermissions,
    ) -> Result<Self, OperationError> {
        Self::acquire_with_permissions_mode(
            scope,
            repo_id,
            permissions,
            false,
            WorktreeLeaseCheckOptions {
                allow_detached: false,
                bypass_reset_recovery_gate: false,
            },
        )
        .await
    }

    #[allow(dead_code)]
    pub(super) async fn acquire_with_permissions_wait(
        scope: &PinnedRequestScope,
        repo_id: &str,
        permissions: LeaseFilePermissions,
    ) -> Result<Self, OperationError> {
        Self::acquire_with_permissions_mode(
            scope,
            repo_id,
            permissions,
            true,
            WorktreeLeaseCheckOptions {
                allow_detached: false,
                bypass_reset_recovery_gate: false,
            },
        )
        .await
    }

    async fn acquire_with_permissions_mode(
        scope: &PinnedRequestScope,
        repo_id: &str,
        permissions: LeaseFilePermissions,
        wait: bool,
        check_options: WorktreeLeaseCheckOptions,
    ) -> Result<Self, OperationError> {
        let key = format!("{repo_id}:{}", scope.scope.storage_key());
        let gitdir_info = scope.gitdir.join("info");
        let path = gitdir_info.join("operation-v2.lock");
        let open_info = gitdir_info.clone();
        let open_path = path.clone();
        // Cancellation can leave only a short filesystem-open task, never a
        // background task waiting for or later acquiring the scope lock. This
        // does not promise a hard deadline for arbitrary filesystem I/O.
        let (file, parent) = tokio::task::spawn_blocking(move || {
            open_files_with_permissions(&open_info, &open_path, permissions)
        })
        .await
        .map_err(|error| {
            OperationError::Storage(format!(
                "cannot prepare operation scope lease '{}' for {key}: {error}",
                path.display()
            ))
        })??;
        if wait {
            loop {
                match file.try_lock() {
                    Ok(()) => break,
                    Err(TryLockError::WouldBlock) => {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(TryLockError::Error(error)) => {
                        return Err(lock_error(TryLockError::Error(error), &key, &path));
                    }
                }
            }
        } else {
            // Git's default lock timeout is zero: one attempt, no waiting or retry.
            file.try_lock()
                .map_err(|error| lock_error(error, &key, &path))?;
        }
        verify_parent(&parent, &gitdir_info)?;
        check_commit_editor_reentry_exclusivity(&scope.gitdir, &key)?;
        check_worktree_lease_gates(&scope.gitdir, check_options)?;
        Ok(Self {
            _file: file,
            _parent: parent,
        })
    }

    /// Acquire the repository lease first and then the worktree lease, both
    /// non-blocking (`try_lock`). Preserves the strict `repository -> worktree`
    /// lock order required by `middleware.rs` (e.g. `CS-19a` amend notes rewrite
    /// phase 2).
    pub async fn acquire_repository_then_worktree_nonblocking(
        scope: &PinnedRequestScope,
        repo_id: &str,
        shared_repository: Option<&str>,
    ) -> Result<(Self, Self), OperationError> {
        let repository_lease = Self::acquire_repository(scope, repo_id, shared_repository).await?;
        let permissions = LeaseFilePermissions::from_shared_repository(shared_repository)?;
        let worktree_lease = Self::acquire_with_permissions(scope, repo_id, permissions).await?;
        Ok((repository_lease, worktree_lease))
    }

    /// Repository-wide lease used by transitions that rewrite shared refs.
    /// Worktree leases intentionally live below this one in the lock order.
    pub async fn acquire_repository(
        scope: &PinnedRequestScope,
        repo_id: &str,
        shared_repository: Option<&str>,
    ) -> Result<Self, OperationError> {
        Self::acquire_repository_with_wait(scope, repo_id, shared_repository, false).await
    }

    /// Acquire the shared-ref lease while waiting for another worktree
    /// lifecycle operation to finish. Worktree add/remove/prune already
    /// serialize on Git's worktree registry lock, so concurrent lifecycle
    /// commands must queue here instead of failing fast before reaching it.
    pub async fn acquire_repository_wait(
        scope: &PinnedRequestScope,
        repo_id: &str,
        shared_repository: Option<&str>,
    ) -> Result<Self, OperationError> {
        Self::acquire_repository_with_wait(scope, repo_id, shared_repository, true).await
    }

    async fn acquire_repository_with_wait(
        scope: &PinnedRequestScope,
        repo_id: &str,
        shared_repository: Option<&str>,
        wait: bool,
    ) -> Result<Self, OperationError> {
        let permissions = LeaseFilePermissions::from_shared_repository(shared_repository)?;
        let key = format!("{repo_id}:repository");
        let path = scope.storage.join("operation-v2-repository.lock");
        let open_path = path.clone();
        let parent_path = scope.storage.clone();
        let (file, parent) = tokio::task::spawn_blocking(move || {
            open_repository_files(&parent_path, &open_path, permissions)
        })
        .await
        .map_err(|error| {
            OperationError::Storage(format!(
                "cannot prepare repository operation lease '{}' for {key}: {error}",
                path.display()
            ))
        })??;
        if wait {
            loop {
                match file.try_lock() {
                    Ok(()) => break,
                    Err(TryLockError::WouldBlock) => {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Err(TryLockError::Error(error)) => {
                        return Err(storage_error(&format!("lock for {key}"), &path, error));
                    }
                }
            }
        } else {
            file.try_lock()
                .map_err(|error| lock_error(error, &key, &path))?;
        }
        verify_parent(&parent, &scope.storage)?;
        Ok(Self {
            _file: file,
            _parent: parent,
        })
    }
}

#[cfg(test)]
fn open_files(info: &Path, path: &Path) -> Result<(File, File), OperationError> {
    open_files_with_permissions(info, path, LeaseFilePermissions::Umask)
}

fn open_files_with_permissions(
    info: &Path,
    path: &Path,
    permissions: LeaseFilePermissions,
) -> Result<(File, File), OperationError> {
    match fs::create_dir(info) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(storage_error("create directory for", info, error)),
    }
    let parent = open_parent(info)?;
    if let Some(shared) = crate::utils::shared_perm::get_shared_mode_for_path(info)
        .map_err(|error| shared_perm_read_error("read core.sharedRepository for", info, error))?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_lease_dir(info, &shared)
            .map_err(|error| shared_perm_write_error("apply shared permissions to", info, error))?;
    }
    let file = open_leaf(&parent, path, permissions.creation_mode())?;
    if !metadata(&file, path)?.is_file() {
        return Err(storage_error(
            "open",
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "lock must be a regular file"),
        ));
    }
    permissions.apply(&file, path)?;
    verify_parent(&parent, info)?;
    Ok((file, parent))
}

fn open_repository_files(
    parent_path: &Path,
    path: &Path,
    permissions: LeaseFilePermissions,
) -> Result<(File, File), OperationError> {
    let parent = open_parent(parent_path)?;
    if let Some(shared) =
        crate::utils::shared_perm::get_shared_mode_for_path(parent_path).map_err(|error| {
            shared_perm_read_error("read core.sharedRepository for", parent_path, error)
        })?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_lease_dir(parent_path, &shared).map_err(
            |error| shared_perm_write_error("apply shared permissions to", parent_path, error),
        )?;
    }
    let file = {
        #[cfg(unix)]
        {
            unix::open_repository_leaf(&parent, path, permissions.creation_mode())?
        }
        #[cfg(not(unix))]
        {
            // Windows file locks reject append-only handles; open read/write.
            open_leaf(&parent, path, permissions.creation_mode())?
        }
    };
    if !metadata(&file, path)?.is_file() {
        return Err(storage_error(
            "open",
            path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "repository lease must be a regular file",
            ),
        ));
    }
    permissions.apply(&file, path)?;
    verify_parent(&parent, parent_path)?;
    Ok((file, parent))
}

fn open_parent(info: &Path) -> Result<File, OperationError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        options
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    }
    let parent = options
        .open(info)
        .map_err(|error| storage_error("open directory for", info, error))?;
    if !metadata(&parent, info)?.is_dir() {
        return Err(storage_error(
            "open directory for",
            info,
            io::Error::new(
                io::ErrorKind::NotADirectory,
                "lease parent must be a directory",
            ),
        ));
    }
    Ok(parent)
}

#[cfg(unix)]
mod unix;

#[cfg(unix)]
use unix::open_leaf;

#[cfg(windows)]
fn open_leaf(_parent: &File, path: &Path, _mode: u32) -> Result<File, OperationError> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(path)
        .map_err(|error| storage_error("open", path, error))
}

#[cfg(not(any(unix, windows)))]
fn open_leaf(_parent: &File, path: &Path, _mode: u32) -> Result<File, OperationError> {
    Err(storage_error(
        "open",
        path,
        io::Error::new(
            io::ErrorKind::Unsupported,
            "no safe scope lease implementation for this platform",
        ),
    ))
}

fn metadata(file: &File, path: &Path) -> Result<Metadata, OperationError> {
    let metadata = file
        .metadata()
        .map_err(|error| storage_error("inspect", path, error))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(storage_error(
                "open",
                path,
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "lease path must not be a reparse point",
                ),
            ));
        }
    }
    Ok(metadata)
}

fn verify_parent(parent: &File, info: &Path) -> Result<(), OperationError> {
    let named = open_parent(info)?;
    let held_id = entry_identity_beneath(parent, Path::new(""))
        .map_err(|error| storage_error("identify directory for", info, error))?;
    let named_id = entry_identity_beneath(&named, Path::new(""))
        .map_err(|error| storage_error("identify directory for", info, error))?;
    if held_id.key != named_id.key {
        return Err(storage_error(
            "verify directory for",
            info,
            io::Error::other("lease directory changed; stop metadata writers before retrying"),
        ));
    }
    Ok(())
}

fn storage_error(action: &str, path: &Path, error: io::Error) -> OperationError {
    OperationError::Storage(format!(
        "cannot {action} operation scope lease '{}': {error}",
        path.display()
    ))
}

fn shared_perm_read_error(action: &str, path: &Path, error: io::Error) -> OperationError {
    OperationError::Cli(
        crate::utils::error::CliError::fatal(format!(
            "cannot {action} operation scope lease '{}': {error}",
            path.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoReadFailed),
    )
}

fn shared_perm_write_error(action: &str, path: &Path, error: io::Error) -> OperationError {
    OperationError::Cli(
        crate::utils::error::CliError::fatal(format!(
            "cannot {action} operation scope lease '{}': {error}",
            path.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed),
    )
}

fn lock_error(error: TryLockError, key: &str, path: &Path) -> OperationError {
    match error {
        TryLockError::WouldBlock => OperationError::LeaseBusy {
            scope_key: key.to_string(),
            path: path.display().to_string(),
        },
        TryLockError::Error(error) => storage_error(&format!("lock for {key}"), path, error),
    }
}

// ===========================================================================
// Editor nested `libra commit` restricted single-use reentry token (ADR-CS-04)
// ===========================================================================

pub const COMMIT_EDITOR_REENTRY_TOKEN_ENV: &str = "LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN";
pub const TEST_COMMIT_NESTED_WAIT_MS_ENV: &str = "LIBRA_TEST_COMMIT_NESTED_WAIT_MS";
const DEFAULT_COMMIT_NESTED_WAIT_MS: u64 = 30_000;
const REENTRY_MUTEX_LOCK_FILE: &str = "commit-editor-reentry.lock";
const REENTRY_GUARD_FILE: &str = "commit-editor-reentry.json";
const REENTRY_NESTED_LOCK_FILE: &str = "commit-editor-nested.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReentryGuardState {
    Active,
    Claimed,
    Completed,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReentryProcessIdentity {
    pub pid: u32,
    pub start_time: Option<u64>,
    pub claim_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReentryGuardRecord {
    pub version: u32,
    pub lease_id: String,
    pub nonce: String,
    pub outer_pid: u32,
    pub outer_start_time: Option<u64>,
    pub state: ReentryGuardState,
    pub claim: Option<ReentryProcessIdentity>,
    #[serde(default)]
    pub safety_lockout: bool,
    #[serde(default)]
    pub lockout_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLiveness {
    AliveMatch,
    Exited,
    PidReused,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitEditorReentryOutcome {
    Unused,
    ClaimedAndCompleted,
    ClaimedAndExited,
}

/// Resolve the bounded wait timeout for an editor-spawned nested `libra commit`.
///
/// `LIBRA_TEST_COMMIT_NESTED_WAIT_MS` is honored ONLY when `LIBRA_TEST=1` is set
/// in the process environment; production runs ignore it and use the fixed
/// 30-second bound.
pub fn resolve_commit_nested_wait_timeout() -> std::time::Duration {
    if is_libra_test_env()
        && let Ok(raw) = std::env::var(TEST_COMMIT_NESTED_WAIT_MS_ENV)
        && let Ok(ms) = raw.trim().parse::<u64>()
    {
        return std::time::Duration::from_millis(ms);
    }
    std::time::Duration::from_millis(DEFAULT_COMMIT_NESTED_WAIT_MS)
}

fn is_libra_test_env() -> bool {
    std::env::var_os("LIBRA_TEST").as_deref() == Some(std::ffi::OsStr::new("1"))
}

pub(super) async fn maybe_pause_at_test_hook(ready_env: &str, go_env: &str) {
    if !is_libra_test_env() {
        return;
    }
    let Some(ready_path) = std::env::var_os(ready_env).filter(|v| !v.is_empty()) else {
        return;
    };
    let ready_path = std::path::PathBuf::from(ready_path);
    if let Some(parent) = ready_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = ready_path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, std::process::id().to_string()).is_ok() {
        let _ = fs::rename(&tmp, &ready_path);
    } else {
        let _ = fs::write(&ready_path, std::process::id().to_string());
    }
    let Some(go_path) = std::env::var_os(go_env).filter(|v| !v.is_empty()) else {
        return;
    };
    let go_path = std::path::PathBuf::from(go_path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !go_path.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[cfg(target_os = "linux")]
fn read_linux_proc_stat(pid: u32) -> Result<Option<(char, u32, u64)>, io::Error> {
    let path = format!("/proc/{pid}/stat");
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let Some(rparen) = raw.rfind(')') else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("malformed /proc/{pid}/stat"),
        ));
    };
    let after = raw
        .get(rparen + 1..)
        .map(str::trim_start)
        .unwrap_or_default();
    let fields: Vec<&str> = after.split_ascii_whitespace().collect();
    // Fields after ')': 0=state(3), 1=ppid(4), ..., 19=starttime(22).
    if fields.len() <= 19 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("short /proc/{pid}/stat"),
        ));
    }
    let state = fields[0]
        .chars()
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing process state field"))?;
    let ppid: u32 = fields[1]
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let starttime: u64 = fields[19]
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(Some((state, ppid, starttime)))
}

#[cfg(target_os = "linux")]
fn current_process_start_time() -> Option<u64> {
    read_linux_proc_stat(std::process::id())
        .ok()
        .flatten()
        .map(|(_, _, starttime)| starttime)
}

#[cfg(windows)]
fn windows_process_creation_time(pid: u32) -> Option<u64> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::{
        Foundation::{FILETIME, HANDLE},
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    // SAFETY: OpenProcess returns either null or a newly owned query-only
    // handle; OwnedHandle closes it on every return path.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a non-null handle just returned by OpenProcess.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit_time = creation;
    let mut kernel_time = creation;
    let mut user_time = creation;
    // SAFETY: `handle` is live and all four FILETIME outputs are writable.
    let queried = unsafe {
        GetProcessTimes(
            handle.as_raw_handle() as HANDLE,
            &mut creation,
            &mut exit_time,
            &mut kernel_time,
            &mut user_time,
        )
    };
    if queried == 0 {
        return None;
    }
    Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

#[cfg(windows)]
fn current_process_start_time() -> Option<u64> {
    windows_process_creation_time(std::process::id())
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
fn current_process_start_time() -> Option<u64> {
    None
}

pub fn current_process_identity(claim_id: String) -> ReentryProcessIdentity {
    ReentryProcessIdentity {
        pid: std::process::id(),
        start_time: current_process_start_time(),
        claim_id,
    }
}

pub fn inspect_process_identity(id: &ReentryProcessIdentity) -> ProcessLiveness {
    #[cfg(target_os = "linux")]
    {
        let Some(expected_start_time) = id.start_time else {
            return ProcessLiveness::Uncertain;
        };
        match read_linux_proc_stat(id.pid) {
            Ok(None) => ProcessLiveness::Exited,
            Ok(Some((state, _ppid, actual_start_time))) => {
                if actual_start_time != expected_start_time {
                    ProcessLiveness::PidReused
                } else if matches!(state, 'Z' | 'X' | 'x') {
                    ProcessLiveness::Exited
                } else {
                    ProcessLiveness::AliveMatch
                }
            }
            Err(_) => ProcessLiveness::Uncertain,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // Without `/proc/<pid>/stat` start_time, `kill(pid, 0) == ESRCH` still
        // proves the process is gone; otherwise return `Uncertain` so callers
        // rely on `commit-editor-nested.lock` release rather than signaling an
        // unverified PID.
        let rc = unsafe { libc::kill(id.pid as libc::pid_t, 0) };
        if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            ProcessLiveness::Exited
        } else {
            ProcessLiveness::Uncertain
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

        use windows_sys::Win32::{
            Foundation::{FILETIME, HANDLE, STILL_ACTIVE},
            System::Threading::{
                GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        };

        const ERROR_INVALID_PARAMETER: i32 = 87;

        let Some(expected_start_time) = id.start_time else {
            return ProcessLiveness::Uncertain;
        };
        // SAFETY: OpenProcess returns either null or a newly owned query-only
        // handle; OwnedHandle closes it unconditionally.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id.pid) };
        if raw.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) {
                ProcessLiveness::Exited
            } else {
                ProcessLiveness::Uncertain
            };
        }
        // SAFETY: `raw` is a non-null handle just returned by OpenProcess.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut creation = zero;
        let mut exit_time = zero;
        let mut kernel_time = zero;
        let mut user_time = zero;
        // SAFETY: `handle` is live and all FILETIME outputs are writable.
        let times_ok = unsafe {
            GetProcessTimes(
                handle.as_raw_handle() as HANDLE,
                &mut creation,
                &mut exit_time,
                &mut kernel_time,
                &mut user_time,
            )
        };
        if times_ok == 0 {
            return ProcessLiveness::Uncertain;
        }
        let mut exit_code = 0u32;
        // SAFETY: `handle` is live and `exit_code` is writable.
        let exit_ok =
            unsafe { GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut exit_code) };
        if exit_ok == 0 {
            return ProcessLiveness::Uncertain;
        }
        let exit_time_ticks =
            ((exit_time.dwHighDateTime as u64) << 32) | exit_time.dwLowDateTime as u64;
        if exit_code != STILL_ACTIVE as u32 || exit_time_ticks != 0 {
            return ProcessLiveness::Exited;
        }
        let actual_start_time =
            ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        if actual_start_time != expected_start_time {
            ProcessLiveness::PidReused
        } else {
            ProcessLiveness::AliveMatch
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = id;
        ProcessLiveness::Uncertain
    }
}

fn open_named_reentry_file(
    info_dir: &Path,
    leaf_name: &str,
    permissions: LeaseFilePermissions,
) -> Result<(File, File), OperationError> {
    let path = info_dir.join(leaf_name);
    match fs::create_dir(info_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(storage_error("create directory for", info_dir, error)),
    }
    let parent = open_parent(info_dir)?;
    if let Some(shared) =
        crate::utils::shared_perm::get_shared_mode_for_path(info_dir).map_err(|error| {
            shared_perm_read_error("read core.sharedRepository for", info_dir, error)
        })?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_lease_dir(info_dir, &shared).map_err(
            |error| shared_perm_write_error("apply shared permissions to", info_dir, error),
        )?;
    }
    let file = {
        #[cfg(unix)]
        {
            use std::{
                ffi::CString,
                os::fd::{AsRawFd, FromRawFd},
            };

            let c_name = CString::new(leaf_name).map_err(|err| {
                OperationError::Storage(format!(
                    "invalid reentry lock filename '{leaf_name}': {err}"
                ))
            })?;
            const OPEN_FLAGS: libc::c_int =
                libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            let mode = permissions.creation_mode() as libc::c_int;
            // SAFETY: parent is a live directory fd, c_name is NUL-terminated,
            // and mode has C's promoted variadic type.
            let fd = unsafe {
                libc::openat(
                    parent.as_raw_fd(),
                    c_name.as_ptr(),
                    OPEN_FLAGS | libc::O_CREAT | libc::O_EXCL,
                    mode,
                )
            };
            let fd = if fd < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EEXIST) {
                    // SAFETY: parent is a live directory fd and c_name is NUL-terminated.
                    let existing_fd =
                        unsafe { libc::openat(parent.as_raw_fd(), c_name.as_ptr(), OPEN_FLAGS) };
                    if existing_fd < 0 {
                        return Err(storage_error("open", &path, io::Error::last_os_error()));
                    }
                    existing_fd
                } else {
                    return Err(storage_error("create", &path, err));
                }
            } else {
                fd
            };
            // SAFETY: openat returned a fresh valid descriptor owned exclusively here.
            unsafe { File::from_raw_fd(fd) }
        }
        #[cfg(windows)]
        {
            open_leaf(&parent, &path, permissions.creation_mode())?
        }
    };
    if !metadata(&file, &path)?.is_file() {
        return Err(storage_error(
            "open",
            &path,
            io::Error::new(io::ErrorKind::InvalidInput, "lock must be a regular file"),
        ));
    }
    permissions.apply(&file, &path)?;
    verify_parent(&parent, info_dir)?;
    Ok((file, parent))
}

fn open_reentry_mutex(info_dir: &Path) -> Result<File, OperationError> {
    let lock_path = info_dir.join(REENTRY_MUTEX_LOCK_FILE);
    let (file, _parent) = open_named_reentry_file(
        info_dir,
        REENTRY_MUTEX_LOCK_FILE,
        LeaseFilePermissions::Umask,
    )?;
    file.lock()
        .map_err(|err| storage_error("lock commit editor reentry mutex", &lock_path, err))?;
    Ok(file)
}

fn read_guard_record(info_dir: &Path) -> Result<Option<ReentryGuardRecord>, OperationError> {
    let guard_path = info_dir.join(REENTRY_GUARD_FILE);
    match fs::read(&guard_path) {
        Ok(bytes) => {
            let record: ReentryGuardRecord = serde_json::from_slice(&bytes).map_err(|err| {
                OperationError::Storage(format!(
                    "corrupt commit editor reentry guard '{}': {err}",
                    guard_path.display()
                ))
            })?;
            Ok(Some(record))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(storage_error(
            "read commit editor reentry guard",
            &guard_path,
            err,
        )),
    }
}

fn write_guard_record_atomic(
    info_dir: &Path,
    record: &ReentryGuardRecord,
) -> Result<(), OperationError> {
    let guard_path = info_dir.join(REENTRY_GUARD_FILE);
    let tmp_name = format!(
        "{REENTRY_GUARD_FILE}.tmp.{}.{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    );
    let tmp_path = info_dir.join(tmp_name);
    let payload = serde_json::to_vec(record)
        .map_err(|err| OperationError::Storage(format!("serialize reentry guard: {err}")))?;
    let write_res = (|| -> io::Result<()> {
        use std::io::Write;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Owner-only 0o600 permissions before writing the bearer token
            // (`lease_id` + `nonce`) so other local users in a shared repo
            // cannot read or steal the reentry token.
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let mut f = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(&payload)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &guard_path)?;
        #[cfg(unix)]
        if let Ok(dir_fd) = File::open(info_dir) {
            let _ = dir_fd.sync_all();
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(storage_error(
            "write commit editor reentry guard",
            &guard_path,
            err,
        ));
    }
    Ok(())
}

fn is_nested_lock_held(info_dir: &Path) -> Result<bool, OperationError> {
    let nested_path = info_dir.join(REENTRY_NESTED_LOCK_FILE);
    if !nested_path.exists() {
        return Ok(false);
    }
    let (file, _parent) = open_named_reentry_file(
        info_dir,
        REENTRY_NESTED_LOCK_FILE,
        LeaseFilePermissions::Umask,
    )?;
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(err)) => {
            Err(storage_error("probe nested commit lock", &nested_path, err))
        }
    }
}

/// Cross-process exclusivity guard checked by external `ScopeLease` acquisitions
/// (ADR-CS-04 crash, PID-reuse, and termination-failure safety).
fn check_commit_editor_reentry_exclusivity(gitdir: &Path, key: &str) -> Result<(), OperationError> {
    let info_dir = gitdir.join("info");
    let guard_path = info_dir.join(REENTRY_GUARD_FILE);
    let nested_path = info_dir.join(REENTRY_NESTED_LOCK_FILE);
    if !guard_path.exists() && !nested_path.exists() {
        return Ok(());
    }
    let _mutex = open_reentry_mutex(&info_dir)?;
    if is_nested_lock_held(&info_dir)? {
        return Err(OperationError::LeaseBusy {
            scope_key: key.to_string(),
            path: nested_path.display().to_string(),
        });
    }
    let Some(record) = (match read_guard_record(&info_dir) {
        Ok(rec) => rec,
        Err(_) => {
            return Err(OperationError::LeaseBusy {
                scope_key: key.to_string(),
                path: guard_path.display().to_string(),
            });
        }
    }) else {
        return Ok(());
    };
    if record.safety_lockout {
        return Err(OperationError::LeaseBusy {
            scope_key: key.to_string(),
            path: guard_path.display().to_string(),
        });
    }
    if record.state == ReentryGuardState::Claimed {
        let Some(claim) = record.claim.as_ref() else {
            return Err(OperationError::LeaseBusy {
                scope_key: key.to_string(),
                path: guard_path.display().to_string(),
            });
        };
        match inspect_process_identity(claim) {
            ProcessLiveness::AliveMatch
            | ProcessLiveness::PidReused
            | ProcessLiveness::Uncertain => {
                return Err(OperationError::LeaseBusy {
                    scope_key: key.to_string(),
                    path: guard_path.display().to_string(),
                });
            }
            ProcessLiveness::Exited => {}
        }
    }
    // We already hold `operation-v2.lock`, `commit-editor-nested.lock` is not
    // held, `safety_lockout` is false, and any claimed nested writer is
    // confirmed exited. Clean up the stale guard file so a double crash does
    // not permanently wedge the repository.
    let _ = fs::remove_file(&guard_path);
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReentryWaitDecision {
    Done(CommitEditorReentryOutcome),
    ContinueWaiting,
    SafetyLockout,
}

fn classify_reentry_wait_step(
    state: ReentryGuardState,
    nested_held: bool,
    liveness: ProcessLiveness,
    has_start_time: bool,
) -> ReentryWaitDecision {
    match state {
        ReentryGuardState::Completed => {
            if !nested_held
                && (matches!(
                    liveness,
                    ProcessLiveness::Exited | ProcessLiveness::PidReused
                ) || !has_start_time)
            {
                // When the nested commit wrote `Completed` and released its OS
                // flock, platforms without `/proc` start_time (`!has_start_time`)
                // recognize completion immediately without waiting the full
                // 30-second timeout; Linux additionally confirms process exit.
                ReentryWaitDecision::Done(CommitEditorReentryOutcome::ClaimedAndCompleted)
            } else {
                ReentryWaitDecision::ContinueWaiting
            }
        }
        ReentryGuardState::Claimed => {
            if !nested_held && liveness == ProcessLiveness::Exited {
                return ReentryWaitDecision::Done(CommitEditorReentryOutcome::ClaimedAndExited);
            }
            match liveness {
                ProcessLiveness::PidReused => ReentryWaitDecision::SafetyLockout,
                ProcessLiveness::Uncertain => {
                    // On non-Linux platforms (`!has_start_time`), a healthy
                    // in-flight nested commit actively holds
                    // `commit-editor-nested.lock`; keep waiting until it
                    // releases the lock or hits the bounded timeout.
                    if !has_start_time && nested_held {
                        ReentryWaitDecision::ContinueWaiting
                    } else {
                        ReentryWaitDecision::SafetyLockout
                    }
                }
                ProcessLiveness::AliveMatch | ProcessLiveness::Exited => {
                    ReentryWaitDecision::ContinueWaiting
                }
            }
        }
        ReentryGuardState::Active | ReentryGuardState::Revoked => {
            ReentryWaitDecision::Done(CommitEditorReentryOutcome::Unused)
        }
    }
}

/// Active outer `commit` reentry session bound to the editor subprocess
/// lifecycle (ADR-CS-04).
pub struct CommitEditorReentrySession {
    info_dir: std::path::PathBuf,
    lease_id: String,
    nonce: String,
    outer_pid: u32,
    finalized: bool,
    keep_guard_on_drop: bool,
}

impl CommitEditorReentrySession {
    pub fn token_value(&self) -> String {
        format!("{}:{}", self.lease_id, self.nonce)
    }

    pub fn env_pair(&self) -> (String, String) {
        (
            COMMIT_EDITOR_REENTRY_TOKEN_ENV.to_string(),
            self.token_value(),
        )
    }

    /// Atomically revoke an unclaimed token or wait (bounded) for a claimed
    /// nested `libra commit` to finish, terminating the verified controlled
    /// process tree on timeout while keeping `ScopeLease` held (ADR-CS-04).
    pub async fn finish_after_editor(
        &mut self,
    ) -> Result<CommitEditorReentryOutcome, crate::utils::error::CliError> {
        use crate::utils::error::{CliError, StableErrorCode};

        maybe_pause_at_test_hook(
            "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_READY_PATH",
            "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_GO_PATH",
        )
        .await;

        let initial = {
            let _mutex = open_reentry_mutex(&self.info_dir).map_err(|err| {
                CliError::conflict(format!("failed to lock commit editor reentry guard: {err}"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            })?;
            let record = read_guard_record(&self.info_dir).map_err(|err| {
                CliError::conflict(format!("failed to read commit editor reentry guard: {err}"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            })?;
            match record {
                Some(mut rec) if rec.lease_id == self.lease_id => match rec.state {
                    ReentryGuardState::Active => {
                        rec.state = ReentryGuardState::Revoked;
                        write_guard_record_atomic(&self.info_dir, &rec).map_err(|err| {
                            CliError::conflict(format!(
                                "failed to revoke commit editor reentry guard: {err}"
                            ))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                        })?;
                        self.finalized = true;
                        return Ok(CommitEditorReentryOutcome::Unused);
                    }
                    ReentryGuardState::Revoked => {
                        self.finalized = true;
                        return Ok(CommitEditorReentryOutcome::Unused);
                    }
                    ReentryGuardState::Claimed | ReentryGuardState::Completed => rec,
                },
                _ => {
                    self.finalized = true;
                    return Ok(CommitEditorReentryOutcome::Unused);
                }
            }
        };

        let _ = initial;
        let timeout = resolve_commit_nested_wait_timeout();
        let deadline = std::time::Instant::now() + timeout;

        loop {
            let step = {
                let _mutex = open_reentry_mutex(&self.info_dir).map_err(|err| {
                    CliError::conflict(format!("failed to lock commit editor reentry guard: {err}"))
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                })?;
                let nested_held = is_nested_lock_held(&self.info_dir).unwrap_or(true);
                let mut rec = match read_guard_record(&self.info_dir) {
                    Ok(Some(rec)) if rec.lease_id == self.lease_id => rec,
                    _ => {
                        self.finalized = true;
                        return Ok(CommitEditorReentryOutcome::ClaimedAndCompleted);
                    }
                };
                let claim = rec.claim.clone();
                let has_start_time = claim.as_ref().is_some_and(|c| c.start_time.is_some());
                let liveness = claim
                    .as_ref()
                    .map(inspect_process_identity)
                    .unwrap_or(ProcessLiveness::Uncertain);

                match classify_reentry_wait_step(rec.state, nested_held, liveness, has_start_time) {
                    ReentryWaitDecision::Done(outcome) => {
                        rec.state = ReentryGuardState::Revoked;
                        let _ = write_guard_record_atomic(&self.info_dir, &rec);
                        self.finalized = true;
                        return Ok(outcome);
                    }
                    ReentryWaitDecision::SafetyLockout => {
                        rec.safety_lockout = true;
                        rec.lockout_reason = Some(
                            "registered nested commit PID was reused or identity could not be verified"
                                .to_string(),
                        );
                        let _ = write_guard_record_atomic(&self.info_dir, &rec);
                        self.keep_guard_on_drop = true;
                        self.finalized = true;
                        return Err(CliError::conflict(
                            "timed out waiting for nested commit: registered process identity no longer matches; keeping scope lease locked for safety",
                        )
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                    }
                    ReentryWaitDecision::ContinueWaiting => {}
                }
                (rec.state, claim, liveness, nested_held)
            };

            if std::time::Instant::now() >= deadline {
                let (state, claim_opt, liveness, nested_held) = step;
                let Some(claim) = claim_opt else {
                    self.engage_safety_lockout("missing claimed nested commit process identity");
                    return Err(CliError::conflict(
                        "timed out waiting for nested commit: missing process identity; keeping scope lease locked for safety",
                    )
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                };
                if matches!(
                    liveness,
                    ProcessLiveness::PidReused | ProcessLiveness::Uncertain
                ) {
                    if state == ReentryGuardState::Completed && !nested_held {
                        self.mark_revoked();
                        self.finalized = true;
                        return Ok(CommitEditorReentryOutcome::ClaimedAndCompleted);
                    }
                    self.engage_safety_lockout(
                        "registered nested commit PID was reused or identity could not be verified",
                    );
                    return Err(CliError::conflict(
                        "timed out waiting for nested commit: registered process identity no longer matches; keeping scope lease locked for safety",
                    )
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                }

                match terminate_verified_process_tree(&claim, self.outer_pid, &self.info_dir).await
                {
                    Ok(()) => {
                        self.mark_revoked();
                        self.finalized = true;
                        return Err(CliError::conflict(
                            "timed out waiting for nested commit; terminated controlled nested commit process tree",
                        )
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                    }
                    Err(reason) => {
                        self.engage_safety_lockout(&reason);
                        return Err(CliError::conflict(format!(
                            "timed out waiting for nested commit: {reason}; keeping scope lease locked for safety"
                        ))
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked));
                    }
                }
            }

            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
    }

    fn mark_revoked(&self) {
        if let Ok(_mutex) = open_reentry_mutex(&self.info_dir)
            && let Ok(Some(mut rec)) = read_guard_record(&self.info_dir)
            && rec.lease_id == self.lease_id
            && !rec.safety_lockout
        {
            rec.state = ReentryGuardState::Revoked;
            let _ = write_guard_record_atomic(&self.info_dir, &rec);
        }
    }

    fn engage_safety_lockout(&mut self, reason: &str) {
        self.keep_guard_on_drop = true;
        self.finalized = true;
        if let Ok(_mutex) = open_reentry_mutex(&self.info_dir)
            && let Ok(Some(mut rec)) = read_guard_record(&self.info_dir)
            && rec.lease_id == self.lease_id
        {
            rec.safety_lockout = true;
            rec.lockout_reason = Some(reason.to_string());
            let _ = write_guard_record_atomic(&self.info_dir, &rec);
        }
    }
}

impl Drop for CommitEditorReentrySession {
    fn drop(&mut self) {
        if self.keep_guard_on_drop {
            return;
        }
        if let Ok(_mutex) = open_reentry_mutex(&self.info_dir)
            && let Ok(Some(rec)) = read_guard_record(&self.info_dir)
            && rec.lease_id == self.lease_id
            && !rec.safety_lockout
        {
            if !self.finalized && rec.state == ReentryGuardState::Claimed {
                // Keep the guard on disk if dropped unexpectedly while a nested
                // writer is still active.
                return;
            }
            let _ = fs::remove_file(self.info_dir.join(REENTRY_GUARD_FILE));
        }
    }
}

/// Issue a new single-use reentry token for an editor launched by outer
/// `libra commit` (ADR-CS-04).
pub fn begin_commit_editor_reentry(
    gitdir: &Path,
) -> Result<CommitEditorReentrySession, OperationError> {
    let info_dir = gitdir.join("info");
    let _mutex = open_reentry_mutex(&info_dir)?;
    let lease_id = uuid::Uuid::now_v7().to_string();
    let nonce = uuid::Uuid::now_v7().to_string();
    let outer_pid = std::process::id();
    let record = ReentryGuardRecord {
        version: 1,
        lease_id: lease_id.clone(),
        nonce: nonce.clone(),
        outer_pid,
        outer_start_time: current_process_start_time(),
        state: ReentryGuardState::Active,
        claim: None,
        safety_lockout: false,
        lockout_reason: None,
    };
    write_guard_record_atomic(&info_dir, &record)?;
    Ok(CommitEditorReentrySession {
        info_dir,
        lease_id,
        nonce,
        outer_pid,
        finalized: false,
        keep_guard_on_drop: false,
    })
}

/// Exclusive handle held by a claimed nested `libra commit` process for its
/// entire operation lifetime (ADR-CS-04). Survives outer `SIGKILL`.
pub(super) struct NestedCommitLease {
    info_dir: std::path::PathBuf,
    lease_id: String,
    claim_id: String,
    completed: bool,
    _nested_lock_file: File,
    _nested_lock_parent: File,
}

impl NestedCommitLease {
    pub(super) fn mark_completed(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;
        if let Ok(_mutex) = open_reentry_mutex(&self.info_dir)
            && let Ok(Some(mut rec)) = read_guard_record(&self.info_dir)
            && rec.lease_id == self.lease_id
            && !rec.safety_lockout
            && rec
                .claim
                .as_ref()
                .is_some_and(|c| c.claim_id == self.claim_id)
        {
            rec.state = ReentryGuardState::Completed;
            let _ = write_guard_record_atomic(&self.info_dir, &rec);
        }
    }
}

impl Drop for NestedCommitLease {
    fn drop(&mut self) {
        self.mark_completed();
    }
}

/// Atomically claim the active editor reentry token for a nested `libra commit`
/// and register the caller's non-reusable process identity (ADR-CS-04).
pub(super) async fn claim_commit_editor_reentry(
    gitdir: &Path,
    token: &str,
    permissions: LeaseFilePermissions,
) -> Result<NestedCommitLease, OperationError> {
    use crate::utils::error::{CliError, StableErrorCode};

    maybe_pause_at_test_hook(
        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_CLAIM_READY_PATH",
        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_CLAIM_GO_PATH",
    )
    .await;

    let info_dir = gitdir.join("info");
    let info_dir_for_blocking = info_dir.clone();
    let token_owned = token.to_string();

    let lease =
        tokio::task::spawn_blocking(move || -> Result<NestedCommitLease, OperationError> {
            let _mutex = open_reentry_mutex(&info_dir_for_blocking)?;
            let Some(mut record) = read_guard_record(&info_dir_for_blocking)? else {
                return Err(OperationError::Cli(
                    CliError::conflict("commit editor reentry token is not active")
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            };
            let expected_token = format!("{}:{}", record.lease_id, record.nonce);
            if expected_token != token_owned
                || record.state == ReentryGuardState::Revoked
                || record.safety_lockout
            {
                return Err(OperationError::Cli(
                    CliError::conflict("commit editor reentry token is not active")
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }
            if matches!(
                record.state,
                ReentryGuardState::Claimed | ReentryGuardState::Completed
            ) {
                return Err(OperationError::Cli(
                    CliError::conflict("commit editor reentry token already claimed")
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }

            // Acquire the dedicated nested-writer OS flock BEFORE transitioning the
            // guard state so outer SIGKILL cannot drop exclusivity.
            let nested_lock_path = info_dir_for_blocking.join(REENTRY_NESTED_LOCK_FILE);
            let (nested_file, nested_parent) = open_named_reentry_file(
                &info_dir_for_blocking,
                REENTRY_NESTED_LOCK_FILE,
                permissions,
            )?;
            match nested_file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => {
                    return Err(OperationError::Cli(
                        CliError::conflict("commit editor reentry token already claimed")
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                    ));
                }
                Err(TryLockError::Error(err)) => {
                    return Err(storage_error(
                        "lock nested commit guard",
                        &nested_lock_path,
                        err,
                    ));
                }
            }

            let claim_id = uuid::Uuid::now_v7().to_string();
            let identity = current_process_identity(claim_id.clone());
            record.state = ReentryGuardState::Claimed;
            record.claim = Some(identity);
            write_guard_record_atomic(&info_dir_for_blocking, &record)?;

            Ok(NestedCommitLease {
                info_dir: info_dir_for_blocking,
                lease_id: record.lease_id,
                claim_id,
                completed: false,
                _nested_lock_file: nested_file,
                _nested_lock_parent: nested_parent,
            })
        })
        .await
        .map_err(|err| {
            OperationError::Storage(format!("claim commit editor reentry task failed: {err}"))
        })??;

    maybe_pause_at_test_hook(
        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH",
        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH",
    )
    .await;

    Ok(lease)
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalOutcome {
    Sent,
    AlreadyExited,
    PidReused,
}

#[cfg(target_os = "linux")]
struct OwnedPidFd(libc::c_int);

#[cfg(target_os = "linux")]
impl Drop for OwnedPidFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an owned file descriptor returned by `pidfd_open`.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn open_verified_pidfd_linux(
    pid: u32,
    expected_start_time: u64,
) -> Result<Result<OwnedPidFd, SignalOutcome>, String> {
    // SAFETY: `SYS_pidfd_open` takes `(pid_t, unsigned int)` and returns a new fd or -1.
    let fd =
        unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) } as libc::c_int;
    if fd < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(Err(SignalOutcome::AlreadyExited));
        }
        return Err(format!("pidfd_open({pid}) failed: {err}"));
    }
    let pidfd = OwnedPidFd(fd);
    // Re-verify `/proc/<pid>/stat` AFTER opening `pidfd`: if the process was
    // already recycled before `pidfd_open`, `actual_start_time` differs and we
    // abort before sending any signal. If it matches, the kernel guarantees
    // `pidfd` stays pinned to this exact process instance even if it exits and
    // its PID is recycled immediately afterward.
    match read_linux_proc_stat(pid) {
        Ok(None) => Ok(Err(SignalOutcome::AlreadyExited)),
        Ok(Some((state, _ppid, actual_start_time))) => {
            if actual_start_time != expected_start_time {
                Ok(Err(SignalOutcome::PidReused))
            } else if matches!(state, 'Z' | 'X' | 'x') {
                Ok(Err(SignalOutcome::AlreadyExited))
            } else {
                Ok(Ok(pidfd))
            }
        }
        Err(err) => Err(format!("failed to verify /proc/{pid}/stat: {err}")),
    }
}

#[cfg(target_os = "linux")]
fn send_signal_pidfd_linux(
    pidfd: &OwnedPidFd,
    signal: libc::c_int,
) -> Result<SignalOutcome, String> {
    // SAFETY: `pidfd.0` is an owned pidfd; null siginfo uses default signal info.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.0,
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    };
    if ret == 0 {
        return Ok(SignalOutcome::Sent);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        return Ok(SignalOutcome::AlreadyExited);
    }
    Err(format!("pidfd_send_signal failed: {err}"))
}

#[cfg(target_os = "linux")]
fn pidfd_has_exited_linux(pidfd: &OwnedPidFd) -> Result<bool, String> {
    let mut pfd = libc::pollfd {
        fd: pidfd.0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: valid single-element `pollfd` pointer with 0ms non-blocking timeout.
    let ret = unsafe { libc::poll(&mut pfd, 1, 0) };
    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            return Ok(false);
        }
        return Err(format!("poll(pidfd) failed: {err}"));
    }
    Ok(ret > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0)
}

#[cfg(target_os = "linux")]
struct TrackedProcessLinux {
    pid: u32,
    start_time: u64,
    pidfd: OwnedPidFd,
}

/// Discover and pin verified descendants of currently LIVE tracked processes.
///
/// For each candidate child of a tracked parent:
/// 1. The parent's pinned `pidfd` is confirmed NOT exited before scanning.
/// 2. The child's `pidfd` is opened and verified against `(child_pid, child_start)`.
/// 3. The child's `/proc/<child_pid>/stat` is re-read AFTER opening `child_pidfd`
///    to confirm `ppid == parent_pid` and `starttime == child_start`.
/// 4. The parent's pinned `pidfd` is confirmed STILL NOT exited AFTER step 3.
///
/// Because `parent_pid` cannot be recycled by the kernel while `parent_pidfd`
/// has not exited, bracketing the child `ppid` verification between two live
/// checks on `parent_pidfd` proves `child` truly belongs to the verified parent
/// instance and prevents signaling any unrelated process from a recycled root
/// or intermediate parent PID.
#[cfg(target_os = "linux")]
fn collect_verified_descendants_linux(
    tracked: &mut Vec<TrackedProcessLinux>,
    outer_pid: u32,
) -> Result<(), String> {
    let mut visited: std::collections::HashSet<(u32, u64)> =
        tracked.iter().map(|p| (p.pid, p.start_time)).collect();
    let mut queue = std::collections::VecDeque::new();
    for (idx, proc) in tracked.iter().enumerate() {
        if !pidfd_has_exited_linux(&proc.pidfd)? {
            queue.push_back(idx);
        }
    }

    while let Some(parent_idx) = queue.pop_front() {
        let (parent_pid, parent_start) = (tracked[parent_idx].pid, tracked[parent_idx].start_time);
        if pidfd_has_exited_linux(&tracked[parent_idx].pidfd)? {
            continue;
        }
        let entries = fs::read_dir("/proc").map_err(|err| format!("read /proc failed: {err}"))?;
        let mut candidates = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if pid == outer_pid || pid == parent_pid {
                continue;
            }
            if let Ok(Some((state, ppid, starttime))) = read_linux_proc_stat(pid)
                && !matches!(state, 'Z' | 'X' | 'x')
                && ppid == parent_pid
                && starttime >= parent_start
                && !visited.contains(&(pid, starttime))
            {
                candidates.push((pid, starttime));
            }
        }

        for (child_pid, child_start) in candidates {
            if pidfd_has_exited_linux(&tracked[parent_idx].pidfd)? {
                break;
            }
            let Ok(Ok(child_fd)) = open_verified_pidfd_linux(child_pid, child_start) else {
                continue;
            };
            let confirmed_child = matches!(
                read_linux_proc_stat(child_pid),
                Ok(Some((state, ppid, starttime)))
                    if !matches!(state, 'Z' | 'X' | 'x')
                        && ppid == parent_pid
                        && starttime == child_start
            );
            if !confirmed_child {
                continue;
            }
            // Bracket check: parent must STILL be alive after pinning child and
            // re-verifying its PPID so parent_pid could not have been recycled.
            if pidfd_has_exited_linux(&tracked[parent_idx].pidfd)? {
                break;
            }
            if visited.insert((child_pid, child_start)) {
                let new_idx = tracked.len();
                tracked.push(TrackedProcessLinux {
                    pid: child_pid,
                    start_time: child_start,
                    pidfd: child_fd,
                });
                queue.push_back(new_idx);
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
async fn terminate_verified_process_tree(
    claim: &ReentryProcessIdentity,
    outer_pid: u32,
    info_dir: &Path,
) -> Result<(), String> {
    if is_libra_test_env()
        && std::env::var_os("LIBRA_TEST_COMMIT_NESTED_FAIL_TERMINATE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    {
        return Err("injected termination failure".to_string());
    }

    let Some(root_start_time) = claim.start_time else {
        return Err("missing process start time".to_string());
    };

    // Pin root pidfd first so we can reliably detect root exit without PID-reuse
    // ambiguity, and verify identity before signalling anything.
    let root_pidfd = match open_verified_pidfd_linux(claim.pid, root_start_time)? {
        Ok(fd) => Some(fd),
        Err(SignalOutcome::AlreadyExited) => None,
        Err(SignalOutcome::PidReused) => {
            return Err("registered nested commit PID was reused".to_string());
        }
        Err(SignalOutcome::Sent) => unreachable!(),
    };

    let mut tracked: Vec<TrackedProcessLinux> = Vec::new();
    if let Some(root_fd) = root_pidfd {
        tracked.push(TrackedProcessLinux {
            pid: claim.pid,
            start_time: root_start_time,
            pidfd: root_fd,
        });
        collect_verified_descendants_linux(&mut tracked, outer_pid)?;
        // Send SIGTERM to all verified processes in the controlled tree.
        for proc in &tracked {
            let _ = send_signal_pidfd_linux(&proc.pidfd, libc::SIGTERM)?;
        }
        // Brief grace wait for clean shutdown.
        let grace_deadline = std::time::Instant::now() + std::time::Duration::from_millis(120);
        while std::time::Instant::now() < grace_deadline {
            let mut all_done = true;
            for proc in &tracked {
                if !pidfd_has_exited_linux(&proc.pidfd)? {
                    all_done = false;
                    break;
                }
            }
            if all_done && !is_nested_lock_held(info_dir).unwrap_or(true) {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        // Re-scan descendants ONLY from tracked processes whose pinned pidfd is
        // still alive (never from an exited root or parent whose PID may have
        // been recycled), then send SIGKILL to every remaining verified process.
        collect_verified_descendants_linux(&mut tracked, outer_pid)?;
        for proc in &tracked {
            if !pidfd_has_exited_linux(&proc.pidfd)? {
                let _ = send_signal_pidfd_linux(&proc.pidfd, libc::SIGKILL)?;
            }
        }
    }

    // Wait for exit confirmation of every tracked process AND release of the
    // nested commit lock.
    let confirm_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mut all_exited = true;
        for proc in &tracked {
            if !pidfd_has_exited_linux(&proc.pidfd)? {
                all_exited = false;
                break;
            }
        }
        let lock_held = is_nested_lock_held(info_dir)
            .map_err(|err| format!("failed to verify nested lock release: {err}"))?;
        if all_exited && !lock_held {
            return Ok(());
        }
        if std::time::Instant::now() >= confirm_deadline {
            return Err(
                "controlled nested commit process tree did not exit after SIGKILL".to_string(),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct WindowsProcessEntry {
    pid: u32,
    parent_pid: u32,
    creation_time: u64,
}

#[cfg(windows)]
fn windows_process_snapshot() -> Result<Vec<WindowsProcessEntry>, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32, Process32First, Process32Next,
            TH32CS_SNAPPROCESS,
        },
    };

    // SAFETY: CreateToolhelp32Snapshot returns either INVALID_HANDLE_VALUE or
    // a fresh owned snapshot handle.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(format!(
            "failed to snapshot Windows processes: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: `snapshot` is a fresh non-invalid handle.
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut raw_entry: PROCESSENTRY32 = unsafe { std::mem::zeroed() };
    raw_entry.dwSize = std::mem::size_of::<PROCESSENTRY32>() as u32;
    let mut entries = Vec::new();
    // SAFETY: snapshot handle and PROCESSENTRY32 output are valid.
    let mut found = unsafe { Process32First(snapshot.as_raw_handle(), &mut raw_entry) };
    while found != 0 {
        if raw_entry.th32ProcessID != 0
            && let Some(creation_time) = windows_process_creation_time(raw_entry.th32ProcessID)
        {
            entries.push(WindowsProcessEntry {
                pid: raw_entry.th32ProcessID,
                parent_pid: raw_entry.th32ParentProcessID,
                creation_time,
            });
        }
        // SAFETY: snapshot handle and PROCESSENTRY32 output remain valid.
        found = unsafe { Process32Next(snapshot.as_raw_handle(), &mut raw_entry) };
    }
    Ok(entries)
}

#[cfg(windows)]
fn windows_descendants_of(
    root_pid: u32,
    root_start_time: u64,
    outer_pid: u32,
    snapshot: &[WindowsProcessEntry],
) -> Vec<WindowsProcessEntry> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let current_pid = std::process::id();
    let mut by_parent: HashMap<u32, Vec<WindowsProcessEntry>> = HashMap::new();
    for entry in snapshot {
        if entry.pid == current_pid || entry.pid == outer_pid {
            continue;
        }
        by_parent.entry(entry.parent_pid).or_default().push(*entry);
    }

    let mut descendants = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::from([(root_pid, root_start_time)]);
    while let Some((parent_pid, parent_start)) = queue.pop_front() {
        let Some(children) = by_parent.get(&parent_pid) else {
            continue;
        };
        for child in children {
            if child.creation_time < parent_start || !visited.insert(child.pid) {
                continue;
            }
            descendants.push(*child);
            queue.push_back((child.pid, child.creation_time));
        }
    }
    descendants
}

#[cfg(windows)]
fn windows_handle_creation_time(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> Result<u64, String> {
    use windows_sys::Win32::{Foundation::FILETIME, System::Threading::GetProcessTimes};

    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut creation = zero;
    let mut exit_time = zero;
    let mut kernel_time = zero;
    let mut user_time = zero;
    // SAFETY: handle is live and all FILETIME outputs are writable.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &mut creation,
            &mut exit_time,
            &mut kernel_time,
            &mut user_time,
        )
    };
    if ok == 0 {
        return Err(format!(
            "failed to query Windows process creation time: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
}

#[cfg(windows)]
fn open_verified_windows_process(
    pid: u32,
    expected_creation_time: u64,
    access: u32,
) -> Result<Option<std::os::windows::io::OwnedHandle>, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    const ERROR_INVALID_PARAMETER: i32 = 87;
    // Query access is always required to verify the incarnation before kill.
    // SAFETY: OpenProcess returns null or a fresh owned process handle.
    let raw = unsafe { OpenProcess(access | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) {
            return Ok(None);
        }
        return Err(format!("failed to open Windows process {pid}: {error}"));
    }
    // SAFETY: `raw` is a fresh non-null process handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let actual_creation_time = windows_handle_creation_time(handle.as_raw_handle() as HANDLE)?;
    if actual_creation_time != expected_creation_time {
        return Err("registered nested commit PID was reused".to_string());
    }
    Ok(Some(handle))
}

#[cfg(windows)]
async fn terminate_verified_process_tree(
    claim: &ReentryProcessIdentity,
    outer_pid: u32,
    info_dir: &Path,
) -> Result<(), String> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::{
        Foundation::{HANDLE, STILL_ACTIVE, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::{
            GetExitCodeProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
            WaitForSingleObject,
        },
    };

    if is_libra_test_env()
        && std::env::var_os("LIBRA_TEST_COMMIT_NESTED_FAIL_TERMINATE").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    {
        return Err("injected termination failure".to_string());
    }

    let Some(root_start_time) = claim.start_time else {
        return Err("missing process start time".to_string());
    };
    let liveness = inspect_process_identity(claim);
    match liveness {
        ProcessLiveness::PidReused => {
            return Err("registered nested commit PID was reused".to_string());
        }
        ProcessLiveness::Uncertain => {
            return Err("could not verify registered nested commit PID".to_string());
        }
        ProcessLiveness::AliveMatch | ProcessLiveness::Exited => {}
    }

    let snapshot = windows_process_snapshot()?;
    let descendants = windows_descendants_of(claim.pid, root_start_time, outer_pid, &snapshot);

    let mut handles = Vec::with_capacity(
        descendants.len() + usize::from(liveness == ProcessLiveness::AliveMatch),
    );
    if liveness == ProcessLiveness::AliveMatch {
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        if let Some(root) = open_verified_windows_process(claim.pid, root_start_time, access)? {
            // SAFETY: root is a verified live process handle.
            if unsafe { TerminateProcess(root.as_raw_handle() as HANDLE, 1) } == 0 {
                // SAFETY: root remains live for this zero-time status check.
                if unsafe { WaitForSingleObject(root.as_raw_handle() as HANDLE, 0) }
                    != WAIT_OBJECT_0
                {
                    return Err(format!(
                        "failed to terminate nested commit process {}: {}",
                        claim.pid,
                        io::Error::last_os_error()
                    ));
                }
            }
            handles.push(root);
        }
    }

    for descendant in descendants {
        let access = PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        let Ok(Some(handle)) =
            open_verified_windows_process(descendant.pid, descendant.creation_time, access)
        else {
            continue;
        };
        // SAFETY: handle is a verified descendant process handle.
        let _ = unsafe { TerminateProcess(handle.as_raw_handle() as HANDLE, 1) };
        handles.push(handle);
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mut all_exited = true;
        for handle in &handles {
            // SAFETY: handle is live and still owned by this scope.
            let status = unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, 0) };
            if status == WAIT_TIMEOUT {
                all_exited = false;
                break;
            }
            if status != WAIT_OBJECT_0 {
                // A terminated process may still report an unusual wait
                // result; verify through GetExitCodeProcess before declaring
                // the tree alive.
                let mut code = 0u32;
                // SAFETY: handle is live and code is writable.
                let ok = unsafe { GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut code) };
                if ok == 0 || code == STILL_ACTIVE as u32 {
                    all_exited = false;
                    break;
                }
            }
        }
        let lock_held = is_nested_lock_held(info_dir)
            .map_err(|error| format!("failed to verify nested lock release: {error}"))?;
        if all_exited && !lock_held {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "controlled nested commit process tree did not exit after termination".to_string(),
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
    }
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
async fn terminate_verified_process_tree(
    _claim: &ReentryProcessIdentity,
    _outer_pid: u32,
    _info_dir: &Path,
) -> Result<(), String> {
    Err("verified process-tree termination is unsupported on this platform".to_string())
}

#[cfg(test)]
mod reentry_unit_tests {
    use super::*;

    #[test]
    #[serial_test::serial(env)]
    fn nested_wait_timeout_honors_env_only_under_libra_test() {
        let _guard = crate::utils::test::ScopedEnvVar::unset("LIBRA_TEST");
        let _wait = crate::utils::test::ScopedEnvVar::set(TEST_COMMIT_NESTED_WAIT_MS_ENV, "250");
        assert_eq!(
            resolve_commit_nested_wait_timeout(),
            std::time::Duration::from_millis(DEFAULT_COMMIT_NESTED_WAIT_MS)
        );
        let _test_on = crate::utils::test::ScopedEnvVar::set("LIBRA_TEST", "1");
        assert_eq!(
            resolve_commit_nested_wait_timeout(),
            std::time::Duration::from_millis(250)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_identity_detects_self_and_start_time_mismatch() {
        let me = current_process_identity("c1".to_string());
        assert!(me.start_time.is_some());
        assert_eq!(inspect_process_identity(&me), ProcessLiveness::AliveMatch);

        let mismatched = ReentryProcessIdentity {
            pid: me.pid,
            start_time: me.start_time.map(|t| t.wrapping_add(1)),
            claim_id: "c2".to_string(),
        };
        assert_eq!(
            inspect_process_identity(&mismatched),
            ProcessLiveness::PidReused
        );
    }

    #[cfg(windows)]
    #[test]
    fn process_identity_detects_self_and_start_time_mismatch() {
        let me = current_process_identity("c1".to_string());
        assert!(
            me.start_time.is_some(),
            "Windows liveness must persist process creation time"
        );
        assert_eq!(inspect_process_identity(&me), ProcessLiveness::AliveMatch);

        let mismatched = ReentryProcessIdentity {
            pid: me.pid,
            start_time: me.start_time.map(|time| time.wrapping_add(1)),
            claim_id: "c2".to_string(),
        };
        assert_eq!(
            inspect_process_identity(&mismatched),
            ProcessLiveness::PidReused
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_terminate_verified_process_tree_kills_verified_child() {
        use std::os::windows::process::CommandExt as _;

        let info = tempfile::tempdir().expect("tempdir");
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn controllable Windows child");
        let pid = child.id();
        let start_time = windows_process_creation_time(pid).expect("child start time");
        let claim = ReentryProcessIdentity {
            pid,
            start_time: Some(start_time),
            claim_id: "matched".to_string(),
        };
        terminate_verified_process_tree(&claim, std::process::id(), info.path())
            .await
            .expect("verified process tree must terminate");
        let status = child.wait().expect("wait terminated child");
        assert!(!status.success(), "child should have been terminated");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_terminate_tree_leaves_mismatched_start_time_pid_alive() {
        use std::os::windows::process::CommandExt as _;

        let info = tempfile::tempdir().expect("tempdir");
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn distinguishable Windows child");
        let pid = child.id();
        let start_time = windows_process_creation_time(pid).expect("child start time");
        let mismatched = ReentryProcessIdentity {
            pid,
            start_time: Some(start_time.wrapping_add(1)),
            claim_id: "reused".to_string(),
        };
        let error = terminate_verified_process_tree(&mismatched, std::process::id(), info.path())
            .await
            .expect_err("mismatched start time must refuse termination");
        assert!(error.contains("reused"), "unexpected error: {error}");
        assert!(
            child.try_wait().expect("probe child").is_none(),
            "mismatched PID must not be terminated"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn exited_windows_process_is_not_reported_alive() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn short-lived Windows process");
        let pid = child.id();
        let start_time =
            windows_process_creation_time(pid).expect("capture child process creation time");
        child.wait().expect("reap short-lived Windows process");
        let identity = ReentryProcessIdentity {
            pid,
            start_time: Some(start_time),
            claim_id: "exited".to_string(),
        };
        assert_eq!(inspect_process_identity(&identity), ProcessLiveness::Exited);
    }

    #[cfg(unix)]
    #[test]
    fn reentry_guard_file_is_owner_only_0600() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let gitdir = dir.path().join(".libra");
        fs::create_dir_all(&gitdir).expect("mkdir .libra");

        let mut session = begin_commit_editor_reentry(&gitdir).expect("begin reentry");
        let guard_path = gitdir.join("info").join(REENTRY_GUARD_FILE);
        let mode = fs::metadata(&guard_path)
            .expect("stat reentry guard")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "initial reentry guard containing bearer token must be 0o600"
        );

        // Replacing the guard on state transition must preserve 0o600.
        session.mark_revoked();
        let mode_after = fs::metadata(&guard_path)
            .expect("stat replaced reentry guard")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_after, 0o600,
            "replaced reentry guard must preserve owner-only 0o600 permissions"
        );
        session.finalized = true;
    }

    #[test]
    fn classify_reentry_wait_step_handles_linux_and_non_linux_transitions() {
        // Non-Linux (`has_start_time = false`): completed + unlocked returns
        // immediately instead of waiting for the full 30s timeout.
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Completed,
                false,
                ProcessLiveness::Uncertain,
                false,
            ),
            ReentryWaitDecision::Done(CommitEditorReentryOutcome::ClaimedAndCompleted)
        );
        // Non-Linux (`has_start_time = false`): active nested commit holding
        // OS flock keeps waiting instead of triggering immediate safety lockout.
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                true,
                ProcessLiveness::Uncertain,
                false,
            ),
            ReentryWaitDecision::ContinueWaiting
        );
        // Non-Linux: crashed/unlocked with confirmed ESRCH exit completes cleanly.
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                false,
                ProcessLiveness::Exited,
                false,
            ),
            ReentryWaitDecision::Done(CommitEditorReentryOutcome::ClaimedAndExited)
        );
        // Non-Linux: unlocked without Completed and unconfirmed exit stays fail-closed.
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                false,
                ProcessLiveness::Uncertain,
                false,
            ),
            ReentryWaitDecision::SafetyLockout
        );

        // Linux (`has_start_time = true`): PID reuse or lost identity fails closed.
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                true,
                ProcessLiveness::PidReused,
                true,
            ),
            ReentryWaitDecision::SafetyLockout
        );
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                true,
                ProcessLiveness::Uncertain,
                true,
            ),
            ReentryWaitDecision::SafetyLockout
        );
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Claimed,
                true,
                ProcessLiveness::AliveMatch,
                true,
            ),
            ReentryWaitDecision::ContinueWaiting
        );
        assert_eq!(
            classify_reentry_wait_step(
                ReentryGuardState::Completed,
                false,
                ProcessLiveness::Exited,
                true,
            ),
            ReentryWaitDecision::Done(CommitEditorReentryOutcome::ClaimedAndCompleted)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_verified_descendants_skips_exited_parent_pidfd() {
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 2"])
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        let (_, _, start_time) = read_linux_proc_stat(pid)
            .expect("read child stat")
            .expect("child stat present");
        let pidfd = open_verified_pidfd_linux(pid, start_time)
            .expect("open pidfd")
            .expect("child alive");
        // Terminate and reap the child so its pidfd reports exited.
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            pidfd_has_exited_linux(&pidfd).expect("poll exited pidfd"),
            "reaped child pidfd must report exited"
        );

        let mut tracked = vec![TrackedProcessLinux {
            pid,
            start_time,
            pidfd,
        }];
        collect_verified_descendants_linux(&mut tracked, std::process::id())
            .expect("collect descendants must succeed cleanly");
        assert_eq!(
            tracked.len(),
            1,
            "exited parent pidfd must never be scanned for descendants"
        );
    }
}

#[cfg(test)]
mod error_tests;

#[cfg(test)]
mod first_open_tests;

#[cfg(all(test, windows))]
mod windows_repository_lock_tests {
    use super::{LeaseFilePermissions, open_repository_files};

    #[test]
    fn repository_lease_file_can_be_locked() {
        let directory = tempfile::tempdir().expect("repository lease fixture");
        let path = directory.path().join("operation-v2-repository.lock");
        let (file, _parent) =
            open_repository_files(directory.path(), &path, LeaseFilePermissions::Umask)
                .expect("open repository lease file");
        file.try_lock().expect("acquire repository lease");
    }
}
