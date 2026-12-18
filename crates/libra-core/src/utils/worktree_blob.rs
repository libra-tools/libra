//! Shared worktree blob materialization primitive (plan issues/470 FM-01,
//! ADR-FM-02/03).
//!
//! Tracked blob writes must:
//! - derive the on-disk permission bits from the entry mode (`100755` -> `0o777`,
//!   `100644` -> `0o666`) and let the kernel apply the process `umask` at
//!   creation time, exactly like Git's `create_file`;
//! - replace existing files through a same-directory temp file plus rename, so
//!   content and permissions become visible together and a stale execute bit is
//!   cleared instead of silently preserved;
//! - keep symbolic-link semantics (replacing an existing entry, never writing
//!   through a directory).
//!
//! The temp-file/rename mechanics are the shared
//! `StreamingAtomicFile`
//! implementation; `util::write_file` stays in use for non-blob files (config,
//! sidecars).

use std::{
    fs::{self, Permissions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::utils::{
    atomic_stream::StreamingAtomicFile, attributes, beneath, util, worktree_conversion,
};

/// POSIX creation permission bits for one tracked blob entry mode (`100755` ->
/// `0o777`, `100644` -> `0o666`), letting the kernel apply the process `umask`.
pub fn worktree_blob_create_mode(executable: bool) -> u32 {
    if executable { 0o777 } else { 0o666 }
}

/// Platform-appropriate creation permissions for one entry mode.
fn worktree_permissions(executable: bool) -> Option<Permissions> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(Permissions::from_mode(worktree_blob_create_mode(
            executable,
        )))
    }
    #[cfg(not(unix))]
    {
        // No POSIX permission bits on this platform; tempfile's defaults apply.
        let _ = executable;
        None
    }
}

#[cfg_attr(windows, allow(dead_code))]
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique same-directory sibling used as the rename source for symlinks.
#[cfg_attr(windows, allow(dead_code))]
fn temp_sibling_path(dest: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = dest
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "blob".to_string());
    dest.with_file_name(format!(
        ".{name}.libra-tmp-{}-{counter}",
        std::process::id()
    ))
}

/// A same-directory staging file that becomes `dest` on
/// [`WorktreeFileWriter::finish`].
///
/// The staging file is created with the mode-derived permissions so the rename
/// publishes content and permissions in one step. Dropping an unfinished writer
/// removes the staging file (the underlying `NamedTempFile` owns it); a failed
/// rename leaves the destination untouched.
pub struct WorktreeFileWriter {
    inner: Option<StreamingAtomicFile>,
    dest: PathBuf,
}

impl WorktreeFileWriter {
    /// Create the staging file next to `dest`, creating parents as needed.
    ///
    /// `executable` selects `0o777` (entry `100755`) or `0o666` (entry
    /// `100644`); the kernel applies the process `umask`.
    pub fn create(dest: &Path, executable: bool) -> io::Result<Self> {
        #[cfg(windows)]
        let dest_buf = crate::utils::path_ntfs::to_extended_length_path_if_needed(dest);
        #[cfg(windows)]
        let dest = dest_buf.as_path();

        let parent = dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let staging_dir = parent.unwrap_or_else(|| Path::new("."));
        let inner = match worktree_permissions(executable) {
            Some(permissions) => {
                StreamingAtomicFile::new_in_with_permissions(staging_dir, false, permissions)?
            }
            None => StreamingAtomicFile::new_in(staging_dir, false)?,
        };
        Ok(Self {
            inner: Some(inner),
            dest: dest.to_path_buf(),
        })
    }

    /// Path of the staging file, for streaming writers that take a path instead
    /// of a writer (for example the LFS downloader).
    pub fn temp_path(&self) -> &Path {
        self.inner
            .as_ref()
            .expect("worktree blob writer is open")
            .temp_path()
    }

    /// Flush and atomically publish the staging file at the destination.
    pub fn finish(mut self) -> io::Result<()> {
        let inner = self.inner.take().expect("worktree blob writer is open");
        inner.persist(&self.dest)
    }
}

impl Write for WorktreeFileWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.inner
            .as_mut()
            .expect("worktree blob writer is open")
            .write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner
            .as_mut()
            .expect("worktree blob writer is open")
            .flush()
    }
}

fn smudged_worktree_content(path: &Path, content: &[u8]) -> io::Result<Option<Vec<u8>>> {
    let Ok(workdir) = util::try_working_dir() else {
        return Ok(None);
    };
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    let Ok(relative) = absolute.strip_prefix(&workdir) else {
        return Ok(None);
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Ok(None);
    }
    let root = beneath::open_root(&workdir)?;
    let attributes = attributes::try_all_attribute_states_beneath(&workdir, &root, relative)?;
    let config = worktree_conversion::current_eol_config();
    let policy = worktree_conversion::resolve_smudge_policy(&attributes, config);
    if matches!(policy, worktree_conversion::SmudgePolicy::Preserve) {
        return Ok(None);
    }
    Ok(Some(worktree_conversion::smudge_bytes(
        content.to_vec(),
        &attributes,
        config,
    )))
}

/// Write `content` to `path` as a regular file with the entry-mode permissions
/// (see [`WorktreeFileWriter`]), applying checkout EOL conversion selected by
/// `.gitattributes` and `core.autocrlf`/`core.eol` when `path` is inside the
/// current worktree.
pub fn write_worktree_blob(path: &Path, content: &[u8], executable: bool) -> io::Result<()> {
    let smudged = smudged_worktree_content(path, content)?;
    let mut writer = WorktreeFileWriter::create(path, executable)?;
    match smudged {
        Some(smudged) => writer.write_all(&smudged)?,
        None => writer.write_all(content)?,
    }
    writer.finish()
}

/// Replace `path` with a symbolic link pointing at `target` (Unix).
///
/// The link is created next to the destination and renamed over it, matching
/// Git's symlink replacement semantics; replacing an existing directory is
/// refused by the rename itself.
#[cfg(unix)]
pub fn write_worktree_symlink(path: &Path, target: &[u8]) -> io::Result<()> {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let temp_path = temp_sibling_path(path);
    // A stale temp from a crashed writer would make the name clash; a symlink
    // is cheap to recreate, so start clean.
    let _ = fs::remove_file(&temp_path);
    symlink(Path::new(OsStr::from_bytes(target)), &temp_path)?;
    match fs::rename(&temp_path, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            Err(error)
        }
    }
}

/// Materialize a Git `120000` link entry according to `core.symlinks`.
///
/// When links are enabled this creates a symbolic link on Unix. When links
/// are disabled (the default on Windows) it writes a regular file containing
/// the raw link target bytes, matching Git's `core.symlinks=false` checkout
/// representation.
pub fn materialize_worktree_link(
    path: &Path,
    target: &[u8],
    symlinks_enabled: bool,
) -> io::Result<()> {
    if symlinks_enabled {
        write_worktree_symlink(path, target)
    } else {
        write_worktree_blob(path, target, false)
    }
}

/// Whether `metadata` describes a Windows directory symlink or junction
/// (a directory entry carrying both `FILE_ATTRIBUTE_DIRECTORY` and
/// `FILE_ATTRIBUTE_REPARSE_POINT`). Such entries must be removed with
/// `remove_dir`, never `remove_file`.
pub fn metadata_is_directory_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let attributes = metadata.file_attributes();
        attributes & FILE_ATTRIBUTE_DIRECTORY != 0 && attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

/// Remove a worktree entry without following symlinks or reparse points.
///
/// Windows directory symlinks and NTFS junctions report `is_dir() == false`
/// from `symlink_metadata`, but must be unlinked with `remove_dir`; using
/// `remove_file` fails with `Access is denied` (os error 5).
pub fn remove_worktree_entry(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if (metadata.is_dir() && !metadata.file_type().is_symlink())
        || metadata_is_directory_reparse(&metadata)
    {
        fs::remove_dir(path)
    } else {
        crate::utils::atomic_write::remove_file_allow_readonly(path)
    }
}

/// Non-Unix platforms materialize Git `120000` entries as regular files
/// containing the raw target bytes, matching Git's Windows checkout behavior.
#[cfg(not(unix))]
pub fn write_worktree_symlink(path: &Path, target: &[u8]) -> io::Result<()> {
    write_worktree_blob(path, target, false)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn writes_and_replaces_regular_files_with_mode_derived_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plain.txt");
        write_worktree_blob(&path, b"hello", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");

        // Replacing an executable blob with a non-executable one must clear the
        // execute bit (the rename publishes the fresh staging permissions).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_worktree_blob(&path, b"run", true).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_ne!(mode & 0o111, 0, "executable entry must set an x bit");
            write_worktree_blob(&path, b"plain", false).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o111, 0, "non-executable entry must clear x bits");
        }
    }

    #[cfg(unix)]
    #[test]
    fn worktree_permissions_request_umask_aware_entry_modes() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(worktree_permissions(true).unwrap().mode() & 0o777, 0o777);
        assert_eq!(worktree_permissions(false).unwrap().mode() & 0o777, 0o666);
    }

    #[cfg(unix)]
    #[test]
    fn worktree_materialization_honors_umask_0002() {
        use std::{env, os::unix::fs::PermissionsExt, process::Command};

        const CHILD_ENV: &str = "LIBRA_TEST_WORKTREE_UMASK_0002";
        if env::var_os(CHILD_ENV).is_some() {
            // This process runs only the selected test, so changing its umask
            // cannot leak into unrelated tests in the parent test process.
            unsafe { libc::umask(0o002) };
            let dir = tempfile::tempdir().expect("temporary worktree");
            let executable = dir.path().join("run.sh");
            let plain = dir.path().join("plain.txt");
            write_worktree_blob(&executable, b"run", true).expect("write executable blob");
            write_worktree_blob(&plain, b"plain", false).expect("write plain blob");
            assert_eq!(
                fs::metadata(executable).unwrap().permissions().mode() & 0o777,
                0o775
            );
            assert_eq!(
                fs::metadata(plain).unwrap().permissions().mode() & 0o777,
                0o664
            );
            return;
        }

        let output = Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "utils::worktree_blob::tests::worktree_materialization_honors_umask_0002",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("run umask regression child");
        assert!(
            output.status.success(),
            "umask child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn dropped_writer_leaves_no_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never-published.txt");
        {
            let mut writer = WorktreeFileWriter::create(&path, false).unwrap();
            writer.write_all(b"partial").unwrap();
            // No finish(): the staging file must not survive the drop.
        }
        assert!(!path.exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging file must be cleaned up: {leftovers:?}"
        );
    }

    #[test]
    fn failed_rename_keeps_destination_and_cleans_staging() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("occupied");
        fs::create_dir(&dest).unwrap();
        let error = write_worktree_blob(&dest, b"content", false).unwrap_err();
        assert!(error.raw_os_error().is_some(), "unexpected error: {error}");
        assert!(dest.is_dir(), "destination directory must survive");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from("occupied")],
            "no staging file may remain"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_writer_replaces_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link");
        write_worktree_blob(&path, b"old", false).unwrap();
        write_worktree_symlink(&path, b"target").unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert_eq!(fs::read_link(&path).unwrap(), PathBuf::from("target"));
    }

    #[test]
    fn materialize_link_without_symlinks_writes_regular_target_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link.txt");
        materialize_worktree_link(&path, b"../target with space", false).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert!(!metadata.file_type().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"../target with space");
    }

    #[cfg(unix)]
    #[test]
    fn materialize_link_with_symlinks_enabled_creates_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link");
        materialize_worktree_link(&path, b"target", true).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert_eq!(fs::read_link(&path).unwrap(), PathBuf::from("target"));
    }

    #[cfg(windows)]
    #[test]
    fn remove_worktree_entry_unlinks_directory_junction_without_touching_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target-dir");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep").unwrap();
        let junction = dir.path().join("junction-dir");
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junction)
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");
        let metadata = fs::symlink_metadata(&junction).unwrap();
        assert!(metadata_is_directory_reparse(&metadata));

        remove_worktree_entry(&junction).unwrap();

        assert!(fs::symlink_metadata(&junction).is_err());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
    }
}
