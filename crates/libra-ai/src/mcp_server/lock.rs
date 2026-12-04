//! Private advisory file locking for `libra agent mcp` (plan-20261019 MC-06, ADR-MC-06).
//!
//! Unlike `control_lock::acquire_control_lock`, this primitive:
//! 1. Walks and pins the private lock directory hierarchy by file descriptor
//!    (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`) via `mkdirat`/`openat`
//!    and verifies each descriptor with `fstat` (mode `0700`, owned by the
//!    current effective UID, no group/other access bits).
//! 2. Opens lock files relative to the pinned, verified parent directory
//!    descriptor via `openat(..., O_RDWR | O_CREAT | O_NOFOLLOW | O_CLOEXEC, 0o600)`
//!    (never re-resolving parent directories by name, never following symlinks,
//!    never truncating or writing PIDs into the target).
//! 3. Verifies via `fstat` on the opened descriptor that the file is a regular
//!    file owned by the current effective UID with owner-only permissions (`0600`)
//!    before taking `LOCK_EX`.

use std::{
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

/// Verified, descriptor-pinned repository storage root directory.
///
/// Holding this descriptor guarantees that private locks acquired beneath it
/// and storage writes targeting [`Self::path`] agree on the exact same directory
/// inode (`(dev, ino)`), preventing storage-path retargeting between lock
/// acquisition and repository writes.
pub struct PinnedStorageRoot {
    path: PathBuf,
    #[cfg(unix)]
    dev: libc::dev_t,
    #[cfg(unix)]
    ino: libc::ino_t,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

impl PinnedStorageRoot {
    /// Canonical, symlink-free path of the verified storage root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-verify that [`Self::path`] still resolves without following symlinks
    /// to the exact same `(dev, ino)` directory pinned at session startup.
    #[cfg(unix)]
    pub fn verify_still_matches(&self) -> Result<(), PrivateLockError> {
        use std::os::fd::AsFd;

        let canonical =
            std::fs::canonicalize(&self.path).map_err(|source| PrivateLockError::Io {
                path: self.path.clone(),
                source,
            })?;
        if canonical != self.path {
            return Err(PrivateLockError::InsecureDir {
                path: self.path.clone(),
                detail: format!(
                    "storage root path was retargeted to '{}'",
                    canonical.display()
                ),
            });
        }
        let reopened = open_base_dir_fd(&self.path)?;
        let stat_buf = fstat_fd(reopened.as_fd(), &self.path)?;
        if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(PrivateLockError::InsecureDir {
                path: self.path.clone(),
                detail: "storage root is no longer a directory".to_string(),
            });
        }
        if stat_buf.st_dev != self.dev || stat_buf.st_ino != self.ino {
            return Err(PrivateLockError::InsecureDir {
                path: self.path.clone(),
                detail: "storage root directory inode changed after lock acquisition".to_string(),
            });
        }
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn verify_still_matches(&self) -> Result<(), PrivateLockError> {
        Err(PrivateLockError::UnsupportedPlatform)
    }
}

impl fmt::Debug for PinnedStorageRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedStorageRoot")
            .field("path", &self.path)
            .finish()
    }
}

/// Canonicalize, verify (`O_NOFOLLOW`, real directory), and pin `storage` by
/// file descriptor so lock acquisition and subsequent storage operations bind
/// to one directory inode.
#[cfg(unix)]
pub fn pin_storage_root(storage: &Path) -> Result<PinnedStorageRoot, PrivateLockError> {
    use std::os::fd::AsFd;

    let sym_meta = std::fs::symlink_metadata(storage).map_err(|source| PrivateLockError::Io {
        path: storage.to_path_buf(),
        source,
    })?;
    if sym_meta.file_type().is_symlink() {
        return Err(PrivateLockError::InsecureDir {
            path: storage.to_path_buf(),
            detail: "storage root must not be a symbolic link".to_string(),
        });
    }
    let canonical = std::fs::canonicalize(storage).map_err(|source| PrivateLockError::Io {
        path: storage.to_path_buf(),
        source,
    })?;
    let fd = open_base_dir_fd(&canonical)?;
    let stat_buf = fstat_fd(fd.as_fd(), &canonical)?;
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(PrivateLockError::InsecureDir {
            path: canonical,
            detail: "storage root is not a directory".to_string(),
        });
    }
    Ok(PinnedStorageRoot {
        path: canonical,
        dev: stat_buf.st_dev,
        ino: stat_buf.st_ino,
        fd,
    })
}

#[cfg(not(unix))]
pub fn pin_storage_root(_storage: &Path) -> Result<PinnedStorageRoot, PrivateLockError> {
    Err(PrivateLockError::UnsupportedPlatform)
}

/// Held advisory file lock; unlocked automatically when dropped or on process exit.
pub struct PrivateLockGuard {
    _file: File,
    path: PathBuf,
}

impl PrivateLockGuard {
    /// Path of the held lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Debug for PrivateLockGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivateLockGuard")
            .field("path", &self.path)
            .finish()
    }
}

/// Failure modes for [`acquire_private_lock`] and [`ensure_private_dir`].
#[derive(Debug)]
pub enum PrivateLockError {
    /// Another live process currently holds the exclusive lock (or wait timed out).
    Busy { path: PathBuf },
    /// The lock directory or an ancestor inside the MCP lock root has unsafe
    /// permissions, ownership, or is a symlink.
    InsecureDir { path: PathBuf, detail: String },
    /// The lock file path is a symlink, not a regular file, or owned by another user.
    InsecureFile { path: PathBuf, detail: String },
    /// Private MCP locks are only supported on Unix platforms.
    UnsupportedPlatform,
    /// Underlying filesystem I/O failure.
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for PrivateLockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { path } => write!(
                f,
                "MCP lock '{}' is already held by another live process",
                path.display()
            ),
            Self::InsecureDir { path, detail } => write!(
                f,
                "MCP lock directory '{}' failed privacy checks: {detail}",
                path.display()
            ),
            Self::InsecureFile { path, detail } => write!(
                f,
                "MCP lock file '{}' failed safety checks: {detail}",
                path.display()
            ),
            Self::UnsupportedPlatform => {
                write!(f, "MCP private locks are only supported on Unix platforms")
            }
            Self::Io { path, source } => {
                write!(f, "MCP lock I/O error at '{}': {source}", path.display())
            }
        }
    }
}

impl std::error::Error for PrivateLockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(unix)]
fn os_str_to_cstring(
    value: &std::ffi::OsStr,
    path: &Path,
) -> Result<std::ffi::CString, PrivateLockError> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(value.as_bytes()).map_err(|_| PrivateLockError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        ),
    })
}

#[cfg(unix)]
fn fstat_fd(fd: std::os::fd::BorrowedFd<'_>, path: &Path) -> Result<libc::stat, PrivateLockError> {
    use std::os::fd::AsRawFd;

    // SAFETY: `libc::stat` is a plain C struct initialized by `fstat` on success.
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid borrowed descriptor and `stat_buf` is valid writable storage.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat_buf) };
    if rc != 0 {
        return Err(PrivateLockError::Io {
            path: path.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    Ok(stat_buf)
}

#[cfg(unix)]
fn verify_private_dir_fd(
    fd: std::os::fd::BorrowedFd<'_>,
    dir: &Path,
) -> Result<(), PrivateLockError> {
    let stat_buf = fstat_fd(fd, dir)?;
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: "path exists and is not a directory".to_string(),
        });
    }
    // SAFETY: `geteuid` has no preconditions and always returns the process euid.
    let euid = unsafe { libc::geteuid() };
    if stat_buf.st_uid != euid {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: format!(
                "directory is owned by uid {}, expected {euid}",
                stat_buf.st_uid
            ),
        });
    }
    let mode = stat_buf.st_mode & 0o777;
    if (stat_buf.st_mode & 0o077) != 0 {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: format!(
                "directory permissions 0o{mode:03o} allow group/other access; chmod 0700 required"
            ),
        });
    }
    Ok(())
}

#[cfg(unix)]
fn open_base_dir_fd(dir: &Path) -> Result<std::os::fd::OwnedFd, PrivateLockError> {
    use std::os::fd::FromRawFd;

    let c_path = os_str_to_cstring(dir.as_os_str(), dir)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    loop {
        // SAFETY: `c_path` is a valid NUL-terminated path and `flags` does not include `O_CREAT`.
        let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
        if raw >= 0 {
            // SAFETY: `raw` is a newly opened valid file descriptor owned exclusively by us.
            return Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(PrivateLockError::InsecureDir {
                path: dir.to_path_buf(),
                detail: "base directory must not be a symbolic link".to_string(),
            });
        }
        if err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(PrivateLockError::InsecureDir {
                path: dir.to_path_buf(),
                detail: "base path exists and is not a directory".to_string(),
            });
        }
        return Err(PrivateLockError::Io {
            path: dir.to_path_buf(),
            source: err,
        });
    }
}

#[cfg(unix)]
fn open_private_dir_at(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    c_name: &std::ffi::CStr,
    full_path: &Path,
) -> Result<Option<std::os::fd::OwnedFd>, PrivateLockError> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    loop {
        // SAFETY: `parent_fd` is a valid directory fd, `c_name` is a valid NUL-terminated
        // single component, and `flags` does not include `O_CREAT`.
        let raw = unsafe { libc::openat(parent_fd.as_raw_fd(), c_name.as_ptr(), flags) };
        if raw >= 0 {
            // SAFETY: `raw` is a newly opened valid file descriptor owned exclusively by us.
            return Ok(Some(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) }));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(PrivateLockError::InsecureDir {
                path: full_path.to_path_buf(),
                detail: "directory must not be a symbolic link".to_string(),
            });
        }
        if err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(PrivateLockError::InsecureDir {
                path: full_path.to_path_buf(),
                detail: "path exists and is not a directory".to_string(),
            });
        }
        return Err(PrivateLockError::Io {
            path: full_path.to_path_buf(),
            source: err,
        });
    }
}

#[cfg(unix)]
fn ensure_and_open_private_child(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    full_path: &Path,
) -> Result<std::os::fd::OwnedFd, PrivateLockError> {
    use std::os::fd::{AsFd, AsRawFd};

    let c_name = os_str_to_cstring(name, full_path)?;
    let fd = match open_private_dir_at(parent_fd, &c_name, full_path)? {
        Some(fd) => fd,
        None => {
            // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a valid NUL-terminated name.
            let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_name.as_ptr(), 0o700) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(PrivateLockError::Io {
                        path: full_path.to_path_buf(),
                        source: err,
                    });
                }
            }
            match open_private_dir_at(parent_fd, &c_name, full_path)? {
                Some(fd) => fd,
                None => {
                    return Err(PrivateLockError::Io {
                        path: full_path.to_path_buf(),
                        source: io::Error::from_raw_os_error(libc::ENOENT),
                    });
                }
            }
        }
    };
    verify_private_dir_fd(fd.as_fd(), full_path)?;
    Ok(fd)
}

#[cfg(unix)]
fn ensure_private_dir_fd(dir: &Path) -> Result<std::os::fd::OwnedFd, PrivateLockError> {
    use std::os::fd::{AsFd, FromRawFd};

    if let Some(name) = dir.file_name() {
        let parent = match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent_fd = open_base_dir_fd(parent)?;
        return ensure_and_open_private_child(parent_fd.as_fd(), name, dir);
    }

    let c_path = os_str_to_cstring(dir.as_os_str(), dir)?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = loop {
        // SAFETY: `c_path` is a valid NUL-terminated path and `flags` does not include `O_CREAT`.
        let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
        if raw >= 0 {
            // SAFETY: `raw` is a newly opened valid file descriptor owned exclusively by us.
            break unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(PrivateLockError::InsecureDir {
                path: dir.to_path_buf(),
                detail: "directory must not be a symbolic link".to_string(),
            });
        }
        if err.raw_os_error() == Some(libc::ENOTDIR) {
            return Err(PrivateLockError::InsecureDir {
                path: dir.to_path_buf(),
                detail: "path exists and is not a directory".to_string(),
            });
        }
        return Err(PrivateLockError::Io {
            path: dir.to_path_buf(),
            source: err,
        });
    };
    verify_private_dir_fd(fd.as_fd(), dir)?;
    Ok(fd)
}

#[cfg(unix)]
struct PinnedPrivateDir {
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
fn pin_private_dir(
    target: &Path,
    pinned: &mut Vec<PinnedPrivateDir>,
) -> Result<usize, PrivateLockError> {
    use std::{os::fd::AsFd, path::Component};

    if let Some(existing_idx) = pinned.iter().position(|entry| entry.path == target) {
        return Ok(existing_idx);
    }

    let anchor_idx = pinned
        .iter()
        .enumerate()
        .filter(|(_, entry)| target.strip_prefix(&entry.path).is_ok())
        .max_by_key(|(_, entry)| entry.path.components().count())
        .map(|(idx, _)| idx);

    if let Some(mut current_idx) = anchor_idx {
        let rel = target
            .strip_prefix(&pinned[current_idx].path)
            .map_err(|_| PrivateLockError::InsecureDir {
                path: target.to_path_buf(),
                detail: "private directory path is not contained within pinned parent".to_string(),
            })?
            .to_path_buf();
        for component in rel.components() {
            match component {
                Component::CurDir => {}
                Component::Normal(name) => {
                    let next_path = pinned[current_idx].path.join(name);
                    let next_fd = ensure_and_open_private_child(
                        pinned[current_idx].fd.as_fd(),
                        name,
                        &next_path,
                    )?;
                    pinned.push(PinnedPrivateDir {
                        path: next_path,
                        fd: next_fd,
                    });
                    current_idx = pinned.len() - 1;
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(PrivateLockError::InsecureDir {
                        path: target.to_path_buf(),
                        detail: "private directory path must not traverse outside pinned parent"
                            .to_string(),
                    });
                }
            }
        }
        return Ok(current_idx);
    }

    let fd = ensure_private_dir_fd(target)?;
    pinned.push(PinnedPrivateDir {
        path: target.to_path_buf(),
        fd,
    });
    Ok(pinned.len() - 1)
}

#[cfg(unix)]
fn open_lock_file_at(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    file_name: &std::ffi::OsStr,
    lock_path: &Path,
) -> Result<File, PrivateLockError> {
    use std::os::fd::{AsRawFd, FromRawFd};

    let c_name = os_str_to_cstring(file_name, lock_path)?;
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    loop {
        // SAFETY: `parent_fd` is a valid verified directory fd, `c_name` is a valid
        // NUL-terminated filename, and the variadic mode argument for `O_CREAT` is
        // passed as `libc::c_uint` per C default argument promotions.
        let raw = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                c_name.as_ptr(),
                flags,
                0o600 as libc::c_uint,
            )
        };
        if raw >= 0 {
            // SAFETY: `raw` is a newly opened valid file descriptor owned exclusively by us.
            return Ok(unsafe { File::from_raw_fd(raw) });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(PrivateLockError::InsecureFile {
                path: lock_path.to_path_buf(),
                detail: "lock file must not be a symbolic link".to_string(),
            });
        }
        if err.raw_os_error() == Some(libc::EISDIR) {
            return Err(PrivateLockError::InsecureFile {
                path: lock_path.to_path_buf(),
                detail: "lock path is not a regular file".to_string(),
            });
        }
        return Err(PrivateLockError::Io {
            path: lock_path.to_path_buf(),
            source: err,
        });
    }
}

/// Ensure `dir` exists as a non-symlink directory owned by the current effective
/// UID with no group or other permission bits (`mode & 0o077 == 0`).
#[cfg(unix)]
pub fn ensure_private_dir(dir: &Path) -> Result<(), PrivateLockError> {
    ensure_private_dir_fd(dir).map(|_| ())
}

/// Acquire an exclusive private advisory lock relative to a verified,
/// descriptor-pinned [`PinnedStorageRoot`], walking `rel_dirs` via
/// `mkdirat`/`openat(O_NOFOLLOW)` directly from the pinned root descriptor
/// without re-resolving the storage pathname.
#[cfg(unix)]
pub fn acquire_private_lock_under_root(
    root: &PinnedStorageRoot,
    rel_dirs: &[&str],
    file_name: &str,
    wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    use std::os::fd::AsFd;

    root.verify_still_matches()?;
    let mut current_path = root.path.clone();
    let mut owned_dir_fd: Option<std::os::fd::OwnedFd> = None;
    for dir_name in rel_dirs {
        if dir_name.is_empty()
            || *dir_name == "."
            || *dir_name == ".."
            || dir_name.contains('/')
            || dir_name.contains('\0')
        {
            return Err(PrivateLockError::InsecureDir {
                path: current_path.join(dir_name),
                detail: "private directory component must be a single path name".to_string(),
            });
        }
        current_path = current_path.join(dir_name);
        let parent_fd = owned_dir_fd
            .as_ref()
            .map(AsFd::as_fd)
            .unwrap_or_else(|| root.fd.as_fd());
        let next_fd = ensure_and_open_private_child(
            parent_fd,
            std::ffi::OsStr::new(dir_name),
            &current_path,
        )?;
        owned_dir_fd = Some(next_fd);
    }

    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.contains('/')
        || file_name.contains('\0')
    {
        return Err(PrivateLockError::InsecureFile {
            path: current_path.join(file_name),
            detail: "lock file component must be a single regular filename".to_string(),
        });
    }
    let lock_path = current_path.join(file_name);
    let parent_fd = owned_dir_fd
        .as_ref()
        .map(AsFd::as_fd)
        .unwrap_or_else(|| root.fd.as_fd());
    let file = open_lock_file_at(parent_fd, std::ffi::OsStr::new(file_name), &lock_path)?;
    drop(owned_dir_fd);
    verify_and_flock_lock_file(file, &lock_path, wait)
}

#[cfg(not(unix))]
pub fn acquire_private_lock_under_root(
    _root: &PinnedStorageRoot,
    _rel_dirs: &[&str],
    _file_name: &str,
    _wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    Err(PrivateLockError::UnsupportedPlatform)
}

#[cfg(unix)]
fn verify_and_flock_lock_file(
    file: File,
    lock_path: &Path,
    wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    use std::{
        os::{fd::AsRawFd, unix::fs::MetadataExt},
        time::Instant,
    };

    let meta = file.metadata().map_err(|source| PrivateLockError::Io {
        path: lock_path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(PrivateLockError::InsecureFile {
            path: lock_path.to_path_buf(),
            detail: "lock path is not a regular file".to_string(),
        });
    }
    // SAFETY: `geteuid` has no preconditions and always returns the process euid.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(PrivateLockError::InsecureFile {
            path: lock_path.to_path_buf(),
            detail: format!("lock file is owned by uid {}, expected {euid}", meta.uid()),
        });
    }
    if (meta.mode() & 0o077) != 0 {
        return Err(PrivateLockError::InsecureFile {
            path: lock_path.to_path_buf(),
            detail: format!(
                "lock file has insecure permissions {:04o}; expected owner-only (0600)",
                meta.mode() & 0o7777
            ),
        });
    }

    let fd = file.as_raw_fd();
    let deadline = wait.map(|timeout| Instant::now() + timeout);
    loop {
        // SAFETY: `fd` is a valid open descriptor owned by `file`.
        let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(PrivateLockGuard {
                _file: file,
                path: lock_path.to_path_buf(),
            });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) || err.raw_os_error() == Some(libc::EAGAIN)
        {
            if let Some(deadline) = deadline
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(15));
                continue;
            }
            return Err(PrivateLockError::Busy {
                path: lock_path.to_path_buf(),
            });
        }
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(PrivateLockError::Io {
            path: lock_path.to_path_buf(),
            source: err,
        });
    }
}

/// Non-Unix stub: private MCP write locks are unsupported off Unix (DEFER-MC-08).
#[cfg(not(unix))]
pub fn ensure_private_dir(_dir: &Path) -> Result<(), PrivateLockError> {
    Err(PrivateLockError::UnsupportedPlatform)
}

/// Acquire an exclusive private advisory lock at `lock_path`, validating and
/// pinning `private_dirs` in order by file descriptor first.
///
/// If `wait` is `None`, fails immediately with [`PrivateLockError::Busy`] when
/// another live process holds the lock. If `wait` is `Some(timeout)`, retries
/// with bounded sleep until `timeout` elapses.
#[cfg(unix)]
pub fn acquire_private_lock(
    private_dirs: &[&Path],
    lock_path: &Path,
    wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    use std::os::{fd::AsFd, unix::ffi::OsStrExt};

    if lock_path.as_os_str().as_bytes().ends_with(b"/") {
        return Err(PrivateLockError::InsecureFile {
            path: lock_path.to_path_buf(),
            detail: "lock path must name a regular file".to_string(),
        });
    }
    let Some(lock_file_name) = lock_path.file_name() else {
        return Err(PrivateLockError::InsecureFile {
            path: lock_path.to_path_buf(),
            detail: "lock path must name a regular file".to_string(),
        });
    };
    let lock_parent = match lock_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(PrivateLockError::InsecureDir {
                path: lock_path.to_path_buf(),
                detail: "lock path has no parent directory".to_string(),
            });
        }
    };

    let mut pinned = Vec::with_capacity(private_dirs.len() + 1);
    for dir in private_dirs {
        pin_private_dir(dir, &mut pinned)?;
    }
    let parent_idx = pin_private_dir(lock_parent, &mut pinned)?;
    let file = open_lock_file_at(pinned[parent_idx].fd.as_fd(), lock_file_name, lock_path)?;
    drop(pinned);
    verify_and_flock_lock_file(file, lock_path, wait)
}

/// Non-Unix stub: private MCP write locks are unsupported off Unix (DEFER-MC-08).
#[cfg(not(unix))]
pub fn acquire_private_lock(
    _private_dirs: &[&Path],
    _lock_path: &Path,
    _wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    Err(PrivateLockError::UnsupportedPlatform)
}

/// Verify that an already-canonicalized directory `dir` is owned by the current
/// effective UID and is not writable by group or other users (`mode & 0o022 == 0`),
/// then open and exclusively lock `file_name` relative to the pinned directory
/// descriptor using `O_CREAT | O_NOFOLLOW` and `0600` regular-file verification.
///
/// Used by the HTTP transport for `--token-out` path ownership locks (MC-13,
/// ADR-MC-07).
#[cfg(unix)]
pub fn acquire_private_lock_in_owned_dir(
    dir: &Path,
    file_name: &str,
    wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    use std::os::fd::AsFd;

    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.contains('/')
        || file_name.contains('\0')
    {
        return Err(PrivateLockError::InsecureFile {
            path: dir.join(file_name),
            detail: "lock file component must be a single regular filename".to_string(),
        });
    }
    let dir_fd = open_base_dir_fd(dir)?;
    let stat_buf = fstat_fd(dir_fd.as_fd(), dir)?;
    if (stat_buf.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: "path exists and is not a directory".to_string(),
        });
    }
    // SAFETY: `geteuid` has no preconditions and always returns the process euid.
    let euid = unsafe { libc::geteuid() };
    if stat_buf.st_uid != euid {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: format!(
                "directory is owned by uid {}, expected {euid}",
                stat_buf.st_uid
            ),
        });
    }
    let mode = stat_buf.st_mode & 0o777;
    if (stat_buf.st_mode & 0o022) != 0 {
        return Err(PrivateLockError::InsecureDir {
            path: dir.to_path_buf(),
            detail: format!(
                "directory permissions 0o{mode:03o} allow group/other write access; remove group/other write bits"
            ),
        });
    }
    let lock_path = dir.join(file_name);
    let file = open_lock_file_at(dir_fd.as_fd(), std::ffi::OsStr::new(file_name), &lock_path)?;
    drop(dir_fd);
    verify_and_flock_lock_file(file, &lock_path, wait)
}

/// Non-Unix stub for [`acquire_private_lock_in_owned_dir`].
#[cfg(not(unix))]
pub fn acquire_private_lock_in_owned_dir(
    _dir: &Path,
    _file_name: &str,
    _wait: Option<Duration>,
) -> Result<PrivateLockGuard, PrivateLockError> {
    Err(PrivateLockError::UnsupportedPlatform)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        fs::{self, Permissions},
        os::unix::fs::{MetadataExt, PermissionsExt},
    };

    use super::*;

    #[test]
    fn rejects_preexisting_lock_file_with_group_or_other_permissions() {
        for mode in [0o644u32, 0o640u32] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            let actors_dir = mcp_dir.join("actors");
            ensure_private_dir(&mcp_dir).expect("create private mcp dir");
            ensure_private_dir(&actors_dir).expect("create private actors dir");
            let lock_path = actors_dir.join("wb.write.lock");
            fs::write(&lock_path, b"").expect("create pre-existing lock file");
            fs::set_permissions(&lock_path, Permissions::from_mode(mode))
                .expect("set insecure lock file permissions");

            let err = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
                .expect_err("insecure pre-existing lock file must be rejected");
            match err {
                PrivateLockError::InsecureFile { path, detail } => {
                    assert_eq!(path, lock_path);
                    assert!(
                        detail.contains("insecure permissions") && detail.contains("0600"),
                        "unexpected detail for mode {mode:04o}: {detail}"
                    );
                }
                other => panic!("expected InsecureFile for mode {mode:04o}, got {other:?}"),
            }
        }
    }

    #[test]
    fn rejects_preexisting_mcp_dir_with_group_or_other_permissions() {
        for mode in [0o755u32, 0o750u32] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            fs::create_dir(&mcp_dir).expect("create mcp dir");
            fs::set_permissions(&mcp_dir, Permissions::from_mode(mode))
                .expect("set insecure dir permissions");

            let dir_err = ensure_private_dir(&mcp_dir)
                .expect_err("group/other accessible mcp dir must be rejected");
            assert!(
                matches!(dir_err, PrivateLockError::InsecureDir { ref path, .. } if path == &mcp_dir),
                "expected InsecureDir for mode {mode:04o}, got {dir_err:?}"
            );

            let lock_path = mcp_dir.join("repo.write.lock");
            let lock_err = acquire_private_lock(&[&mcp_dir], &lock_path, None)
                .expect_err("acquire_private_lock must reject group/other accessible dir");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureDir { ref path, .. } if path == &mcp_dir),
                "expected InsecureDir from acquire_private_lock for mode {mode:04o}, got {lock_err:?}"
            );
        }
    }

    #[test]
    fn fresh_private_lock_dir_and_file_succeed_with_strict_modes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mcp_dir = tmp.path().join("mcp");
        let actors_dir = mcp_dir.join("actors");
        let lock_path = actors_dir.join("wb.write.lock");

        let guard = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
            .expect("fresh private lock acquisition must succeed");
        assert_eq!(guard.path(), lock_path.as_path());

        let mcp_mode = fs::symlink_metadata(&mcp_dir).expect("stat mcp_dir").mode();
        let actors_mode = fs::symlink_metadata(&actors_dir)
            .expect("stat actors_dir")
            .mode();
        let lock_mode = fs::symlink_metadata(&lock_path)
            .expect("stat lock_path")
            .mode();
        assert_eq!(mcp_mode & 0o077, 0, "mcp_dir must be owner-only");
        assert_eq!(actors_mode & 0o077, 0, "actors_dir must be owner-only");
        assert_eq!(lock_mode & 0o077, 0, "lock file must be owner-only");

        let busy_err = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
            .expect_err("held exclusive flock must reject concurrent acquisition");
        assert!(
            matches!(busy_err, PrivateLockError::Busy { ref path } if path == &lock_path),
            "expected Busy while lock is held, got {busy_err:?}"
        );

        drop(guard);

        let guard2 = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
            .expect("re-acquiring existing 0600 lock in 0700 dir must succeed");
        assert_eq!(guard2.path(), lock_path.as_path());
    }

    #[test]
    fn rejects_symlinked_private_dirs_and_lock_file() {
        use std::os::unix::fs::symlink;

        // 1. Outermost private dir (`mcp`) is a symlink to another 0700 dir.
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let real_dir = tmp.path().join("real_mcp");
            fs::create_dir(&real_dir).expect("create real_mcp");
            fs::set_permissions(&real_dir, Permissions::from_mode(0o700)).expect("chmod 0700");
            let mcp_link = tmp.path().join("mcp");
            symlink(&real_dir, &mcp_link).expect("symlink mcp");
            let actors_dir = mcp_link.join("actors");
            let lock_path = actors_dir.join("wb.write.lock");

            let dir_err =
                ensure_private_dir(&mcp_link).expect_err("symlinked mcp dir must be rejected");
            assert!(
                matches!(dir_err, PrivateLockError::InsecureDir { ref path, .. } if path == &mcp_link),
                "expected InsecureDir for symlinked mcp dir, got {dir_err:?}"
            );

            let lock_err = acquire_private_lock(&[&mcp_link, &actors_dir], &lock_path, None)
                .expect_err("acquire_private_lock must reject symlinked mcp dir");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureDir { ref path, .. } if path == &mcp_link),
                "expected InsecureDir for symlinked mcp dir, got {lock_err:?}"
            );
        }

        // 2. Nested private dir (`mcp/actors`) is a symlink to another 0700 dir.
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            ensure_private_dir(&mcp_dir).expect("create private mcp dir");
            let real_actors = tmp.path().join("real_actors");
            fs::create_dir(&real_actors).expect("create real_actors");
            fs::set_permissions(&real_actors, Permissions::from_mode(0o700)).expect("chmod 0700");
            let actors_link = mcp_dir.join("actors");
            symlink(&real_actors, &actors_link).expect("symlink actors");
            let lock_path = actors_link.join("wb.write.lock");

            let lock_err = acquire_private_lock(&[&mcp_dir, &actors_link], &lock_path, None)
                .expect_err("acquire_private_lock must reject symlinked actors dir");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureDir { ref path, .. } if path == &actors_link),
                "expected InsecureDir for symlinked actors dir, got {lock_err:?}"
            );

            // Also rejected when `actors` is omitted from `private_dirs` and walked via `lock_path.parent()`.
            let implicit_err = acquire_private_lock(&[&mcp_dir], &lock_path, None)
                .expect_err("implicit lock parent walk must reject symlinked actors dir");
            assert!(
                matches!(implicit_err, PrivateLockError::InsecureDir { ref path, .. } if path == &actors_link),
                "expected InsecureDir for implicitly walked symlinked actors dir, got {implicit_err:?}"
            );
        }

        // 3. Regular file at intermediate private dir path (`mcp/actors`).
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            ensure_private_dir(&mcp_dir).expect("create private mcp dir");
            let actors_file = mcp_dir.join("actors");
            fs::write(&actors_file, b"").expect("create file at actors path");
            let lock_path = actors_file.join("wb.write.lock");

            let lock_err = acquire_private_lock(&[&mcp_dir, &actors_file], &lock_path, None)
                .expect_err("file at private dir path must be rejected");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureDir { ref path, .. } if path == &actors_file),
                "expected InsecureDir for file at actors path, got {lock_err:?}"
            );
        }

        // 4. Symlinked lock file inside verified private dir.
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            let actors_dir = mcp_dir.join("actors");
            ensure_private_dir(&mcp_dir).expect("create private mcp dir");
            ensure_private_dir(&actors_dir).expect("create private actors dir");
            let target_file = tmp.path().join("victim.lock");
            fs::write(&target_file, b"").expect("create victim file");
            fs::set_permissions(&target_file, Permissions::from_mode(0o600)).expect("chmod 0600");
            let lock_path = actors_dir.join("wb.write.lock");
            symlink(&target_file, &lock_path).expect("symlink lock file");

            let lock_err = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
                .expect_err("symlinked lock file must be rejected");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureFile { ref path, .. } if path == &lock_path),
                "expected InsecureFile for symlinked lock file, got {lock_err:?}"
            );
        }

        // 5. Directory at lock file path inside verified private dir.
        {
            let tmp = tempfile::tempdir().expect("tempdir");
            let mcp_dir = tmp.path().join("mcp");
            let actors_dir = mcp_dir.join("actors");
            ensure_private_dir(&mcp_dir).expect("create private mcp dir");
            ensure_private_dir(&actors_dir).expect("create private actors dir");
            let lock_path = actors_dir.join("wb.write.lock");
            fs::create_dir(&lock_path).expect("create dir at lock path");
            fs::set_permissions(&lock_path, Permissions::from_mode(0o700)).expect("chmod 0700");

            let lock_err = acquire_private_lock(&[&mcp_dir, &actors_dir], &lock_path, None)
                .expect_err("directory at lock file path must be rejected");
            assert!(
                matches!(lock_err, PrivateLockError::InsecureFile { ref path, .. } if path == &lock_path),
                "expected InsecureFile for dir at lock path, got {lock_err:?}"
            );
        }
    }

    #[test]
    fn pinned_storage_root_rejects_symlink_and_detects_retarget() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_a = tmp.path().join("storage_a");
        let real_b = tmp.path().join("storage_b");
        fs::create_dir(&real_a).expect("create storage_a");
        fs::create_dir(&real_b).expect("create storage_b");

        // Symlinked storage root must be rejected at pin time.
        let link_storage = tmp.path().join("storage_link");
        symlink(&real_a, &link_storage).expect("symlink storage_link");
        let err =
            pin_storage_root(&link_storage).expect_err("symlinked storage root must be rejected");
        assert!(
            matches!(err, PrivateLockError::InsecureDir { .. }),
            "expected InsecureDir for symlinked storage root, got {err:?}"
        );

        // Pinning a real storage root allows locking beneath it, and swapping
        // the directory at that pathname fails `verify_still_matches`.
        let pinned = pin_storage_root(&real_a).expect("pin storage_a");
        let _guard =
            acquire_private_lock_under_root(&pinned, &["mcp", "actors"], "bot.write.lock", None)
                .expect("lock beneath pinned storage root");
        pinned
            .verify_still_matches()
            .expect("unmodified pinned storage root stays valid");

        let moved_a = tmp.path().join("storage_a_moved");
        fs::rename(&real_a, &moved_a).expect("move storage_a aside");
        fs::rename(&real_b, &real_a).expect("retarget storage_a to storage_b");
        let swap_err = pinned
            .verify_still_matches()
            .expect_err("retargeted storage root must fail verification");
        assert!(
            matches!(swap_err, PrivateLockError::InsecureDir { .. }),
            "expected InsecureDir after storage retarget, got {swap_err:?}"
        );
    }
}
