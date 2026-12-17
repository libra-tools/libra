//! Shared async materialization for worktree blobs that may be Git LFS pointers.
//!
//! Non-pointer blobs are written through the standard atomic worktree writer.
//! Pointer blobs are resolved from `.libra/lfs/objects` or downloaded through
//! the LFS client (which persists verified objects) and then streamed into the
//! destination with mode-derived permissions.

use std::{fs, io, path::Path};

use crate::{
    internal::protocol::lfs_client::LFSClient,
    utils::{
        lfs, util,
        worktree_blob::{WorktreeFileWriter, write_worktree_blob},
    },
};

#[cfg(unix)]
fn ensure_private_tmp_dir(tmp_dir: &Path) -> io::Result<()> {
    use std::os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, OpenOptionsExt},
    };

    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(tmp_dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(tmp_dir)?;
    // SAFETY: `dir` is an open directory descriptor that was just opened with
    // O_DIRECTORY | O_NOFOLLOW; fchmod changes its mode without following paths.
    let rc = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_tmp_dir(tmp_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(tmp_dir)
}

fn create_private_lfs_download_path() -> Result<tempfile::TempPath, String> {
    let base_dir = match util::try_get_storage_path(None) {
        Ok(storage_dir) => {
            let tmp_dir = storage_dir.join("tmp");
            ensure_private_tmp_dir(&tmp_dir).map_err(|error| {
                format!(
                    "failed to prepare private LFS staging directory '{}': {error}",
                    tmp_dir.display()
                )
            })?;
            tmp_dir
        }
        Err(_) => std::env::temp_dir(),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix("libra-lfs-download-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }
    let named = builder.tempfile_in(&base_dir).map_err(|error| {
        format!(
            "failed to create private LFS download staging file in '{}': {error}",
            base_dir.display()
        )
    })?;
    Ok(named.into_temp_path())
}

fn copy_regular_file_to_worktree(
    source: &Path,
    dest_abs: &Path,
    executable: bool,
) -> Result<(), String> {
    let mut source_file = fs::File::open(source).map_err(|error| {
        format!(
            "failed to open LFS object source '{}': {error}",
            source.display()
        )
    })?;
    let mut writer = WorktreeFileWriter::create(dest_abs, executable).map_err(|error| {
        format!(
            "failed to create staging file for '{}': {error}",
            dest_abs.display()
        )
    })?;
    io::copy(&mut source_file, &mut writer).map_err(|error| {
        format!(
            "failed to copy LFS object into '{}': {error}",
            dest_abs.display()
        )
    })?;
    drop(source_file);
    writer.finish().map_err(|error| {
        format!(
            "failed to publish materialized LFS object at '{}': {error}",
            dest_abs.display()
        )
    })
}

/// Materialize `content` at `dest_abs`, smudging a valid LFS pointer to its
/// payload. Returns an error string suitable for wrapping in command errors.
pub(crate) async fn write_worktree_entry(
    dest_abs: &Path,
    content: &[u8],
    executable: bool,
) -> Result<(), String> {
    let Some((oid, size)) = lfs::parse_pointer_data(content) else {
        return write_worktree_blob(dest_abs, content, executable).map_err(|error| {
            format!(
                "failed to write worktree file '{}': {error}",
                dest_abs.display()
            )
        });
    };

    if util::try_get_storage_path(None).is_ok() {
        let cache_path = lfs::lfs_object_path(&oid);
        if fs::symlink_metadata(&cache_path).is_ok_and(|metadata| metadata.file_type().is_file()) {
            return copy_regular_file_to_worktree(&cache_path, dest_abs, executable);
        }
    }

    Box::pin(async move {
        let tmp_download = create_private_lfs_download_path()?;
        let tmp_download_path: &Path = tmp_download.as_ref();
        let client = LFSClient::get().await.map_err(|error| {
            format!(
                "failed to initialize LFS client while materializing '{}': {error:#}",
                dest_abs.display()
            )
        })?;
        client
            .download_object(&oid, size, tmp_download_path, None)
            .await
            .map_err(|error| {
                format!(
                    "failed to download LFS object {oid} for '{}': {error:#}",
                    dest_abs.display()
                )
            })?;
        copy_regular_file_to_worktree(tmp_download_path, dest_abs, executable)
    })
    .await
}
