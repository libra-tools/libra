//! Streaming crash-safe atomic replacement for payloads that cannot be held in memory.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use tempfile::NamedTempFile;

use crate::utils::atomic_write::{ensure_dir_exists, fsync_parent_dir};

/// A same-filesystem temporary file finalized with atomic replacement.
pub struct StreamingAtomicFile {
    temporary: NamedTempFile,
    staging_dir: PathBuf,
    sync: bool,
}

impl StreamingAtomicFile {
    /// Create a writer in a staging directory, durably creating its ancestors
    /// when `sync` is enabled. The target may be selected after streaming.
    pub fn new_in(staging_dir: &Path, sync: bool) -> io::Result<Self> {
        Self::new_in_with_optional_permissions(staging_dir, sync, None)
    }

    /// Create a writer with an explicit creation mode. This is reserved for
    /// public repository objects whose historical contract is `0666 & umask`;
    /// private state continues to use [`Self::new_in`] and tempfile's 0600
    /// default.
    pub fn new_in_with_permissions(
        staging_dir: &Path,
        sync: bool,
        permissions: fs::Permissions,
    ) -> io::Result<Self> {
        Self::new_in_with_optional_permissions(staging_dir, sync, Some(permissions))
    }

    fn new_in_with_optional_permissions(
        staging_dir: &Path,
        sync: bool,
        permissions: Option<fs::Permissions>,
    ) -> io::Result<Self> {
        ensure_dir_exists(staging_dir, sync)?;
        let mut builder = tempfile::Builder::new();
        if let Some(permissions) = permissions {
            builder.permissions(permissions);
        }
        #[cfg(windows)]
        let temporary = builder.tempfile_in(extended_absolute_path(staging_dir, 32)?)?;
        #[cfg(not(windows))]
        let temporary = builder.tempfile_in(staging_dir)?;
        Ok(Self {
            temporary,
            staging_dir: staging_dir.to_path_buf(),
            sync,
        })
    }

    /// Path of the staging temp file, for streaming writers that take a path
    /// instead of a writer (for example the LFS downloader).
    pub(crate) fn temp_path(&self) -> &Path {
        self.temporary.path()
    }

    /// Borrow the open staging file handle (for pre-publication operations such
    /// as applying shared repository permissions via `fchmod` before rename).
    pub fn as_file(&self) -> &fs::File {
        self.temporary.as_file()
    }

    /// Set the final shared-object mode on the open staging file before publication.
    #[cfg(unix)]
    pub fn set_permissions(&self, permissions: fs::Permissions) -> io::Result<()> {
        self.temporary.as_file().set_permissions(permissions)
    }

    /// Flush/fsync the payload, atomically replace `target`, and sync affected
    /// directories where the platform supports it.
    pub fn persist(self, target: &Path) -> io::Result<()> {
        self.persist_with_post_replace_hook(target, || Ok(()))
    }

    /// Publish `target` only when it does not already exist (ADR-FL-03).
    /// Symlinks and concurrent creators fail without replacing the destination.
    #[cfg(feature = "fastcdc")]
    pub(crate) fn persist_create_new(mut self, target: &Path) -> io::Result<()> {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            Some(_) => Path::new("."),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("atomic stream target has no parent: {}", target.display()),
                ));
            }
        };
        ensure_dir_exists(parent, self.sync)?;
        match fs::symlink_metadata(target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::other(
                    "range export refuses to write through a symlink target",
                ));
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "range export target already exists",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.temporary.flush()?;
        if self.sync {
            self.temporary.as_file().sync_all()?;
        }
        let temporary = self.temporary.path().to_path_buf();
        match fs::hard_link(&temporary, target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "range export target already exists",
                ));
            }
            Err(error) => return Err(error),
        }
        // Drop removes the staging path; the hard-linked destination keeps the
        // bytes. A failure after the link still leaves a complete file.
        drop(self.temporary);
        if self.sync {
            fsync_parent_dir(parent)?;
            if self.staging_dir != parent {
                fsync_parent_dir(&self.staging_dir)?;
            }
        }
        Ok(())
    }

    /// Variant used by recovery tests that need to stop after the replacement
    /// is visible but before its directory entry is synced. Production callers
    /// use [`Self::persist`], whose hook is a no-op.
    pub(crate) fn persist_with_post_replace_hook<F>(
        mut self,
        target: &Path,
        post_replace: F,
    ) -> io::Result<()>
    where
        F: FnOnce() -> io::Result<()>,
    {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            Some(_) => Path::new("."),
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("atomic stream target has no parent: {}", target.display()),
                ));
            }
        };
        ensure_dir_exists(parent, self.sync)?;
        self.temporary.flush()?;
        if self.sync {
            self.temporary.as_file().sync_all()?;
        }
        persist_temporary(self.temporary, target, self.sync)?;
        post_replace()?;
        if self.sync {
            fsync_parent_dir(parent)?;
            if self.staging_dir != parent {
                fsync_parent_dir(&self.staging_dir)?;
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn persist_temporary(temporary: NamedTempFile, target: &Path, _sync: bool) -> io::Result<()> {
    temporary.persist(target).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(windows)]
const TRANSIENT_REPLACE_DELAYS_MS: &[u64] = &[5, 10, 20, 40, 80, 100, 100, 100];

#[cfg(windows)]
fn extended_absolute_path(path: &Path, extra_units: usize) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    Ok(
        crate::utils::path_ntfs::to_extended_length_path_if_needed_with_margin(
            &absolute,
            extra_units,
        ),
    )
}

#[cfg(windows)]
fn persist_temporary(temporary: NamedTempFile, target: &Path, sync: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        SetFileAttributesW,
    };

    // Both paths go directly to Win32 below. Extend them here so stock Windows
    // installations with LongPathsEnabled=0 can replace files beyond MAX_PATH.
    let source_path = extended_absolute_path(temporary.path(), 0)?;
    let destination_path = extended_absolute_path(target, 0)?;
    let source_wide = crate::utils::windows_fs::wide(source_path.as_os_str())?;
    let destination_wide = crate::utils::windows_fs::wide(destination_path.as_os_str())?;

    // NamedTempFile sets FILE_ATTRIBUTE_TEMPORARY. Clear it on the private
    // staging path before publishing the final file.
    // SAFETY: `source_wide` is NUL-terminated and names our private staging file.
    if unsafe { SetFileAttributesW(source_wide.as_ptr(), FILE_ATTRIBUTE_NORMAL) } == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut flags = MOVEFILE_REPLACE_EXISTING;
    if sync {
        flags |= MOVEFILE_WRITE_THROUGH;
    }
    let temporary = temporary.into_temp_path();
    retry_replace(temporary, &destination_path, |temporary| {
        // SAFETY: both buffers are NUL-terminated and live for the synchronous call.
        let moved = unsafe { MoveFileExW(source_wide.as_ptr(), destination_wide.as_ptr(), flags) };
        if moved == 0 {
            return Err((io::Error::last_os_error(), temporary));
        }
        Ok(())
    })
}

#[cfg(windows)]
fn retry_replace<S, F>(mut state: S, target: &Path, mut op: F) -> io::Result<()>
where
    F: FnMut(S) -> Result<(), (io::Error, S)>,
{
    let mut cleared_readonly = false;
    let mut attempt = 0usize;
    loop {
        match op(state) {
            Ok(()) => return Ok(()),
            Err((error, next_state)) => {
                state = next_state;
                if !cleared_readonly && should_retry_readonly_replace(target, &error) {
                    match crate::utils::windows_fs::clear_path_readonly(target) {
                        Ok(()) => {}
                        Err(clear_error) if clear_error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => return Err(error),
                    }
                    cleared_readonly = true;
                    continue;
                }
                if attempt < TRANSIENT_REPLACE_DELAYS_MS.len()
                    && is_transient_replace_error(target, &error)
                {
                    std::thread::sleep(std::time::Duration::from_millis(
                        TRANSIENT_REPLACE_DELAYS_MS[attempt],
                    ));
                    attempt += 1;
                    continue;
                }
                return Err(error);
            }
        }
    }
}

#[cfg(windows)]
fn target_is_directory(target: &Path) -> bool {
    fs::symlink_metadata(target)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_transient_replace_error(target: &Path, error: &io::Error) -> bool {
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };

    let raw_error = error.raw_os_error();
    if raw_error == Some(ERROR_SHARING_VIOLATION as i32)
        || raw_error == Some(ERROR_LOCK_VIOLATION as i32)
    {
        return true;
    }
    if error.kind() == io::ErrorKind::PermissionDenied
        || raw_error == Some(ERROR_ACCESS_DENIED as i32)
    {
        return !target_is_directory(target);
    }
    false
}

#[cfg(windows)]
fn should_retry_readonly_replace(target: &Path, error: &io::Error) -> bool {
    use std::os::windows::fs::MetadataExt;

    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY;

    if error.kind() != io::ErrorKind::PermissionDenied && error.raw_os_error() != Some(5) {
        return false;
    }
    fs::symlink_metadata(target)
        .map(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_READONLY != 0)
        .unwrap_or(false)
}

impl Write for StreamingAtomicFile {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.temporary.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.temporary.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::StreamingAtomicFile;

    #[cfg(windows)]
    fn long_test_directory(root: &std::path::Path, minimum_units: usize) -> std::path::PathBuf {
        use std::os::windows::ffi::OsStrExt;

        let mut directory = root.to_path_buf();
        while directory.as_os_str().encode_wide().count() < minimum_units {
            directory.push("atomic-stream-long-path");
        }
        std::fs::create_dir_all(&directory).expect("create long path directory");
        directory
    }

    #[cfg(windows)]
    #[test]
    fn windows_streaming_replace_handles_long_paths() {
        use std::os::windows::ffi::OsStrExt;

        for sync in [false, true] {
            let temp = tempfile::tempdir().expect("create long path test directory");
            let staging = long_test_directory(temp.path(), 232);
            let target_parent = long_test_directory(&staging, 252);
            let target = target_parent
                .join("created-shard")
                .join("long-target-payload-file.bin");
            assert!(
                target.as_os_str().encode_wide().count() >= 275,
                "test target must exceed MAX_PATH: {}",
                target.display()
            );

            let mut writer = StreamingAtomicFile::new_in(&staging, sync)
                .expect("create long-path streaming atomic writer");
            writer
                .write_all(b"first payload")
                .expect("write initial long-path payload");
            writer
                .persist(&target)
                .expect("publish initial long-path payload");
            assert_eq!(
                std::fs::read(&target).expect("read initial long-path payload"),
                b"first payload",
                "sync = {sync}"
            );

            let mut writer = StreamingAtomicFile::new_in(&staging, sync)
                .expect("create second long-path streaming atomic writer");
            writer
                .write_all(b"replacement payload")
                .expect("write replacement long-path payload");
            writer
                .persist(&target)
                .expect("overwrite long-path payload");
            assert_eq!(
                std::fs::read(&target).expect("read replacement long-path payload"),
                b"replacement payload",
                "sync = {sync}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_streaming_replace_replaces_long_read_only_target() {
        use std::os::windows::ffi::OsStrExt;

        for sync in [false, true] {
            let temp = tempfile::tempdir().expect("create long readonly test directory");
            let directory = long_test_directory(temp.path(), 252);
            let target = directory.join("long-readonly-target-file.bin");
            assert!(
                target.as_os_str().encode_wide().count() >= 275,
                "readonly target must exceed MAX_PATH: {}",
                target.display()
            );
            std::fs::write(&target, b"old").expect("seed long readonly target");
            let mut permissions = std::fs::metadata(&target)
                .expect("stat long readonly target")
                .permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&target, permissions).expect("mark long target read-only");

            let mut writer = StreamingAtomicFile::new_in(&directory, sync)
                .expect("create streaming atomic writer for long readonly target");
            writer
                .write_all(b"new")
                .expect("write replacement payload for long readonly target");
            writer
                .persist(&target)
                .expect("replace long read-only target atomically");
            assert_eq!(
                std::fs::read(&target).expect("read replaced long readonly target"),
                b"new",
                "sync = {sync}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn streaming_replace_replaces_read_only_target() {
        for sync in [false, true] {
            let temp = tempfile::tempdir().expect("create readonly test directory");
            let target = temp.path().join("readonly.txt");
            std::fs::write(&target, b"old").expect("seed readonly target");
            let mut permissions = std::fs::metadata(&target)
                .expect("stat readonly target")
                .permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(&target, permissions).expect("mark target read-only");

            let mut writer = StreamingAtomicFile::new_in(temp.path(), sync)
                .expect("create streaming atomic writer");
            writer.write_all(b"new").expect("write replacement payload");
            writer
                .persist(&target)
                .expect("replace read-only target atomically");
            assert_eq!(
                std::fs::read(&target).expect("read replaced target"),
                b"new"
            );
        }
    }

    #[test]
    fn streaming_replace_creates_nested_parents_and_replaces_full_contents() {
        let temp = tempfile::tempdir().expect("create atomic stream test directory");
        let staging = temp.path().join("staging");
        let target = temp.path().join("objects/ab/cd/object");
        std::fs::create_dir_all(&staging).expect("create staging directory");
        std::fs::create_dir_all(target.parent().expect("target parent"))
            .expect("create initial target parent");
        std::fs::write(&target, b"truncated old payload").expect("seed target");

        let mut writer =
            StreamingAtomicFile::new_in(&staging, true).expect("create streaming atomic writer");
        writer.write_all(b"complete").expect("stream payload");
        writer.persist(&target).expect("persist streamed payload");

        assert_eq!(std::fs::read(&target).expect("read target"), b"complete");

        let nested_target = temp.path().join("objects/ef/01/new-object");
        let mut nested_writer =
            StreamingAtomicFile::new_in(&staging, true).expect("create second atomic writer");
        nested_writer
            .write_all(b"new payload")
            .expect("stream nested payload");
        nested_writer
            .persist(&nested_target)
            .expect("persist into newly created shard parents");
        assert_eq!(
            std::fs::read(nested_target).expect("read nested target"),
            b"new payload"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_persist_retries_transient_contention() {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt, thread, time::Duration};

        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        for sync in [false, true] {
            let temp = tempfile::tempdir().expect("create contention test directory");
            let target = temp.path().join("contended.txt");
            std::fs::write(&target, b"old").expect("seed contended target");
            let holder = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&target)
                .expect("open contended target");
            let releaser = thread::spawn(move || {
                thread::sleep(Duration::from_millis(30));
                drop(holder);
            });

            let mut writer = StreamingAtomicFile::new_in(temp.path(), sync)
                .expect("create streaming atomic writer");
            writer
                .write_all(b"new payload")
                .expect("write replacement payload");
            writer
                .persist(&target)
                .expect("persist replacement after contention clears");
            releaser.join().expect("join contention releaser");
            assert_eq!(
                std::fs::read(&target).expect("read replaced target"),
                b"new payload",
                "sync = {sync}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_persist_fails_fast_on_directory_target() {
        let temp = tempfile::tempdir().expect("create directory target test directory");
        let target = temp.path().join("directory-target");
        std::fs::create_dir(&target).expect("create directory target");

        assert!(!super::is_transient_replace_error(
            &target,
            &std::io::Error::from_raw_os_error(5),
        ));

        for sync in [false, true] {
            let mut writer = StreamingAtomicFile::new_in(temp.path(), sync)
                .expect("create streaming atomic writer");
            writer
                .write_all(b"new payload")
                .expect("write replacement payload");
            assert!(
                writer.persist(&target).is_err(),
                "persist must fail for directory target with sync = {sync}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_persist_propagates_persistent_contention() {
        use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};

        use windows_sys::Win32::{
            Foundation::{ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION},
            Storage::FileSystem::FILE_SHARE_READ,
        };

        for sync in [false, true] {
            let temp = tempfile::tempdir().expect("create persistent contention directory");
            let target = temp.path().join("persistent-contention.txt");
            std::fs::write(&target, b"old").expect("seed contended target");
            let holder = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&target)
                .expect("hold contended target");

            let mut writer = StreamingAtomicFile::new_in(temp.path(), sync)
                .expect("create streaming atomic writer");
            writer
                .write_all(b"new payload")
                .expect("write replacement payload");
            let result = writer.persist(&target);
            drop(holder);
            let error = result.expect_err("persist must fail while target remains contended");
            let raw_error = error.raw_os_error();
            assert!(
                raw_error == Some(ERROR_ACCESS_DENIED as i32)
                    || raw_error == Some(ERROR_SHARING_VIOLATION as i32)
                    || raw_error == Some(ERROR_LOCK_VIOLATION as i32),
                "persist lost contention error for sync = {sync}: {error:?}"
            );
        }
    }
}
