//! Windows implementation of the signed-upgrade install-directory capability.

use std::{
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    EntryKind, FLOORS_LOCK_FILE_NAME, InstallDir, InstallDirError, LOCK_FILE_NAME, UpgradeLock,
    validate_entry_name,
};
use crate::utils::{object, windows_fs};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

fn io_error(name: &str, error: io::Error) -> InstallDirError {
    InstallDirError::Io {
        name: name.to_string(),
        detail: error.to_string(),
        raw_os_error: error.raw_os_error(),
    }
}

impl InstallDir {
    pub fn open_validated(path: &std::path::Path) -> Result<Self, InstallDirError> {
        if !path.is_absolute() {
            return Err(InstallDirError::NotAbsolute(path.to_path_buf()));
        }
        let canonical = path.canonicalize().map_err(|error| InstallDirError::Open {
            path: path.to_path_buf(),
            detail: error.to_string(),
        })?;
        let dir =
            windows_fs::open_mutable_tree(&canonical).map_err(|error| InstallDirError::Open {
                path: canonical.clone(),
                detail: error.to_string(),
            })?;
        windows_fs::ensure_directory_not_publicly_writable(&canonical).map_err(|error| {
            InstallDirError::Validation {
                path: canonical.clone(),
                detail: format!(
                    "the install directory is writable by another identity: {error}; move Libra to a user-owned directory with an owner-only ACL"
                ),
            }
        })?;
        Ok(Self {
            dir,
            path: canonical,
        })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn stat_entry(&self, name: &str) -> Result<Option<EntryKind>, InstallDirError> {
        validate_entry_name(name)?;
        let entry = match windows_fs::inspect_entry_at(&self.dir, OsStr::new(name)) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(name, error)),
        };
        if entry.reparse_point {
            return Ok(Some(EntryKind::Symlink));
        }
        if entry.directory {
            return Ok(Some(EntryKind::Directory));
        }
        let file = windows_fs::open_at(&self.dir, OsStr::new(name), false)
            .map_err(|error| io_error(name, error))?;
        let metadata = file.metadata().map_err(|error| io_error(name, error))?;
        if !metadata.is_file() {
            return Ok(Some(EntryKind::Other));
        }
        Ok(Some(EntryKind::Regular {
            size: metadata.len(),
            mode: 0o600,
        }))
    }

    pub fn read_file(&self, name: &str) -> Result<Option<Vec<u8>>, InstallDirError> {
        validate_entry_name(name)?;
        let mut file = match object::open_regular_file_at_no_follow(&self.dir, OsStr::new(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(name, error)),
        };
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| io_error(name, error))?;
        Ok(Some(bytes))
    }

    pub fn write_file_atomic(
        &self,
        name: &str,
        bytes: &[u8],
        _mode: u32,
    ) -> Result<(), InstallDirError> {
        validate_entry_name(name)?;
        let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".tmp-{}-{nonce}-{name}", std::process::id());
        let mut tmp = windows_fs::create_private_file_at(&self.dir, OsStr::new(&tmp_name))
            .map_err(|error| io_error(name, error))?;
        if let Err(error) = tmp.write_all(bytes).and_then(|()| tmp.sync_all()) {
            drop(tmp);
            let _ = windows_fs::remove_private_file_at(&self.dir, OsStr::new(&tmp_name));
            return Err(io_error(name, error));
        }
        if let Err(error) =
            windows_fs::publish_private_file_replacing(&tmp, &self.dir, OsStr::new(name))
        {
            drop(tmp);
            let _ = windows_fs::remove_private_file_at(&self.dir, OsStr::new(&tmp_name));
            return Err(io_error(name, error));
        }
        drop(tmp);
        self.fsync_dir()
    }

    pub fn rename_entry(&self, from: &str, to: &str) -> Result<(), InstallDirError> {
        validate_entry_name(from)?;
        validate_entry_name(to)?;
        let entry = windows_fs::inspect_entry_at(&self.dir, OsStr::new(from))
            .map_err(|error| io_error(from, error))?;
        if entry.directory || entry.reparse_point {
            return Err(InstallDirError::NotRegular {
                name: from.to_string(),
            });
        }
        windows_fs::rename_file_at(
            &self.dir,
            OsStr::new(from),
            entry.identity,
            &self.dir,
            OsStr::new(to),
        )
        .map_err(|error| io_error(from, error))?;
        self.fsync_dir()
    }

    pub fn rename_entry_replacing(&self, from: &str, to: &str) -> Result<(), InstallDirError> {
        validate_entry_name(from)?;
        validate_entry_name(to)?;
        let entry = windows_fs::inspect_entry_at(&self.dir, OsStr::new(from))
            .map_err(|error| io_error(from, error))?;
        if entry.directory || entry.reparse_point {
            return Err(InstallDirError::NotRegular {
                name: from.to_string(),
            });
        }
        windows_fs::rename_file_at_replacing(
            &self.dir,
            OsStr::new(from),
            entry.identity,
            &self.dir,
            OsStr::new(to),
        )
        .map_err(|error| io_error(from, error))?;
        self.fsync_dir()
    }

    pub fn remove_file(&self, name: &str) -> Result<bool, InstallDirError> {
        validate_entry_name(name)?;
        let entry = match windows_fs::inspect_entry_at(&self.dir, OsStr::new(name)) {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error(name, error)),
        };
        if entry.directory || entry.reparse_point {
            return Err(InstallDirError::NotRegular {
                name: name.to_string(),
            });
        }
        windows_fs::remove_entry_at(&self.dir, OsStr::new(name), entry.identity, false)
            .map_err(|error| io_error(name, error))?;
        self.fsync_dir()?;
        Ok(true)
    }

    pub fn fsync_dir(&self) -> Result<(), InstallDirError> {
        match self.dir.sync_all() {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::Unsupported
                ) =>
            {
                // Directory FlushFileBuffers support depends on the Windows
                // filesystem/provider. The file itself was already synced and
                // the rename is atomic; keep that stronger guarantee without
                // failing every update on providers that reject directory sync.
                Ok(())
            }
            Err(error) => Err(io_error(".", error)),
        }
    }

    fn open_lock(&self, name: &str) -> Result<fs::File, InstallDirError> {
        windows_fs::open_private_lock_at(&self.dir, OsStr::new(name))
            .map_err(|error| io_error(name, error))
    }

    pub fn try_lock(&self) -> Result<Option<UpgradeLock>, InstallDirError> {
        let file = self.open_lock(LOCK_FILE_NAME)?;
        if windows_fs::try_lock(&file).map_err(|error| io_error(LOCK_FILE_NAME, error))? {
            Ok(Some(UpgradeLock { _file: file }))
        } else {
            Ok(None)
        }
    }

    pub fn lock_blocking(&self) -> Result<UpgradeLock, InstallDirError> {
        let file = self.open_lock(LOCK_FILE_NAME)?;
        windows_fs::lock_blocking(&file).map_err(|error| io_error(LOCK_FILE_NAME, error))?;
        Ok(UpgradeLock { _file: file })
    }

    pub fn lock_floors_blocking(&self) -> Result<UpgradeLock, InstallDirError> {
        let file = self.open_lock(FLOORS_LOCK_FILE_NAME)?;
        windows_fs::lock_blocking(&file).map_err(|error| io_error(FLOORS_LOCK_FILE_NAME, error))?;
        Ok(UpgradeLock { _file: file })
    }

    pub fn try_lock_floors(&self) -> Result<Option<UpgradeLock>, InstallDirError> {
        let file = self.open_lock(FLOORS_LOCK_FILE_NAME)?;
        if windows_fs::try_lock(&file).map_err(|error| io_error(FLOORS_LOCK_FILE_NAME, error))? {
            Ok(Some(UpgradeLock { _file: file }))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned_dir() -> (tempfile::TempDir, std::path::PathBuf, InstallDir) {
        let temp = tempfile::tempdir().expect("tempdir");
        let install = temp.path().join("install");
        windows_fs::create_private_directory(&install)
            .expect("create owner-only install directory");
        let path = install.canonicalize().expect("canonical path");
        let dir = InstallDir::open_validated(&path).expect("validated install directory");
        (temp, path, dir)
    }

    #[test]
    fn atomic_replace_round_trips_and_removes() {
        let (_temp, _path, dir) = owned_dir();
        dir.write_file_atomic("libra.exe", b"old", 0o600)
            .expect("write old");
        dir.write_file_atomic("libra.exe", b"new", 0o600)
            .expect("replace with new");
        assert_eq!(
            dir.read_file("libra.exe").expect("read").as_deref(),
            Some(&b"new"[..])
        );
        dir.rename_entry("libra.exe", "backup.exe").expect("rename");
        assert!(dir.remove_file("backup.exe").expect("remove"));
        assert!(!dir.remove_file("backup.exe").expect("already absent"));
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let (_temp, path, first) = owned_dir();
        let second = InstallDir::open_validated(&path).expect("second install directory");
        let held = first.try_lock().expect("try lock").expect("first lock");
        assert!(second.try_lock().expect("second try").is_none());
        drop(held);
        assert!(second.try_lock().expect("after drop").is_some());
    }

    #[test]
    fn sharing_violation_accepts_running_image_access_denied_and_sharing_codes() {
        for code in [5, 32] {
            let error = InstallDirError::Io {
                name: "libra.exe".into(),
                detail: format!("synthetic os error {code}"),
                raw_os_error: Some(code),
            };
            assert!(error.is_sharing_violation(), "os error {code}");
        }
        assert!(
            !InstallDirError::Io {
                name: "libra.exe".into(),
                detail: "synthetic os error 2".into(),
                raw_os_error: Some(2),
            }
            .is_sharing_violation()
        );
    }
}
