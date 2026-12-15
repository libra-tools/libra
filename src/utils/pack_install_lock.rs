//! Cross-process serialization lock for content-addressed pack installation.
//!
//! Shared by `fetch`, `bundle unbundle`, and `--bundle-uri` (`CLN-10`). The lock
//! file itself is persistent on disk; only the OS-level exclusive lock is held
//! for the lifetime of [`PackInstallLock`] and released automatically on drop
//! or process termination.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

/// Serialize installers of the same content-addressed pack across processes.
/// The lock file is persistent, but the OS lock is released on process death.
#[derive(Debug)]
pub(crate) struct PackInstallLock {
    _file: fs::File,
}

impl PackInstallLock {
    /// Acquire the pack installation lock at `path`, polling until `timeout`
    /// elapses. Returns `io::ErrorKind::TimedOut` if the lock remains contended
    /// after `timeout`.
    pub(crate) async fn acquire(path: &Path, timeout: Duration) -> io::Result<Self> {
        Self::acquire_with_on_wait(path, timeout, || {}).await
    }

    /// Acquire the pack installation lock, invoking `on_first_wait` once if the
    /// first non-blocking attempt finds the lock contended and the caller is
    /// about to wait.
    pub(crate) async fn acquire_with_on_wait<F>(
        path: &Path,
        timeout: Duration,
        mut on_first_wait: F,
    ) -> io::Result<Self>
    where
        F: FnMut(),
    {
        let deadline = Instant::now() + timeout;
        let mut notified_wait = false;
        loop {
            match try_lock_pack_install(path) {
                Ok(Some(file)) => return Ok(Self { _file: file }),
                Ok(None) if Instant::now() < deadline => {
                    if !notified_wait {
                        notified_wait = true;
                        on_first_wait();
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Ok(None) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting for pack installation lock '{}'",
                            path.display()
                        ),
                    ));
                }
                Err(source) => return Err(source),
            }
        }
    }
}

#[cfg(unix)]
pub(crate) fn try_lock_pack_install(path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;

    // Rust requires write access when creating a file. A later user in a
    // shared repository may only have read access to the persistent lock file,
    // which is sufficient for flock, so open existing files read-only.
    let file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => fs::File::open(path)?,
        Err(source) => return Err(source),
    };
    // SAFETY: flock operates on the owned descriptor, which outlives the lock.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Ok(Some(file));
    }
    let source = io::Error::last_os_error();
    match source.raw_os_error() {
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
        _ => Err(source),
    }
}

#[cfg(windows)]
pub(crate) fn try_lock_pack_install(path: &Path) -> io::Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;

    let open = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => Ok(file),
        Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
            fs::OpenOptions::new().read(true).share_mode(0).open(path)
        }
        Err(source) => Err(source),
    };
    match open {
        Ok(file) => Ok(Some(file)),
        Err(source) if matches!(source.raw_os_error(), Some(32 | 33)) => Ok(None),
        Err(source) => Err(source),
    }
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn try_lock_pack_install(_path: &Path) -> io::Result<Option<fs::File>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cross-process pack installation locking is unsupported on this platform",
    ))
}
