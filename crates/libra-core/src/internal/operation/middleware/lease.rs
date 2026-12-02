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
        check_worktree_lease_gates(&scope.gitdir, check_options)?;
        Ok(Self {
            _file: file,
            _parent: parent,
        })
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
