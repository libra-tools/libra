//! Lightweight in-memory rollback snapshots for worktree file mutations.
//!
//! A multi-file checkout/merge/apply can fail halfway (for example because a
//! Windows file is locked). Snapshotting the small set of touched paths before
//! the first deletion or write lets the command restore the exact previous
//! content and permissions instead of leaving worktree files out of sync with
//! an already-published index.

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone)]
enum SnapshotKind {
    Missing,
    Directory,
    File {
        bytes: Vec<u8>,
        permissions: fs::Permissions,
    },
    Symlink {
        target: PathBuf,
        directory: bool,
    },
    Special,
}

#[derive(Debug, Clone)]
struct SnapshottedEntry {
    relative: PathBuf,
    kind: SnapshotKind,
}

#[derive(Debug)]
pub(crate) struct WorktreeRollback {
    workdir: PathBuf,
    entries: Vec<SnapshottedEntry>,
    absent_parents: BTreeSet<PathBuf>,
}

impl WorktreeRollback {
    /// Capture the current content/mode (or absence marker) of `paths`.
    ///
    /// Callers must validate and preflight every path before calling this
    /// helper; a read failure here aborts before any worktree mutation starts.
    pub(crate) fn capture<I, P>(workdir: &Path, paths: I) -> io::Result<Self>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut unique = BTreeSet::new();
        for path in paths {
            let relative = path.as_ref().to_path_buf();
            validate_relative(&relative)?;
            unique.insert(relative);
        }

        let mut entries = Vec::with_capacity(unique.len());
        let mut absent_parents = BTreeSet::new();
        for relative in unique {
            let full = workdir.join(&relative);
            let kind = match fs::symlink_metadata(&full) {
                Ok(metadata)
                    if metadata.file_type().is_symlink()
                        || crate::utils::worktree_blob::metadata_is_directory_reparse(
                            &metadata,
                        ) =>
                {
                    let target = fs::read_link(&full).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "failed to read symlink '{}' for rollback snapshot: {error}",
                                full.display()
                            ),
                        )
                    })?;
                    let directory =
                        crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata)
                            || fs::metadata(&full).map(|m| m.is_dir()).unwrap_or(false);
                    SnapshotKind::Symlink { target, directory }
                }
                Ok(metadata) if metadata.is_dir() => SnapshotKind::Directory,
                Ok(metadata) if metadata.is_file() => {
                    let bytes = fs::read(&full).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "failed to read '{}' for rollback snapshot: {error}",
                                full.display()
                            ),
                        )
                    })?;
                    SnapshotKind::File {
                        bytes,
                        permissions: metadata.permissions(),
                    }
                }
                Ok(_metadata) => SnapshotKind::Special,
                Err(error) if is_absent_path_error(&error) => {
                    for ancestor in relative
                        .ancestors()
                        .skip(1)
                        .take_while(|ancestor| !ancestor.as_os_str().is_empty())
                    {
                        if fs::symlink_metadata(workdir.join(ancestor))
                            .is_err_and(|error| is_absent_path_error(&error))
                        {
                            absent_parents.insert(ancestor.to_path_buf());
                        }
                    }
                    SnapshotKind::Missing
                }
                Err(error) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "failed to inspect '{}' for rollback snapshot: {error}",
                            full.display()
                        ),
                    ));
                }
            };
            entries.push(SnapshottedEntry { relative, kind });
        }
        Ok(Self {
            workdir: workdir.to_path_buf(),
            entries,
            absent_parents,
        })
    }

    /// Restore every snapshotted path to its pre-mutation state.
    pub(crate) fn rollback(&self) -> io::Result<()> {
        let mut first_error: Option<io::Error> = None;
        let mut ordered: Vec<&SnapshottedEntry> = Vec::new();
        for entry in &self.entries {
            let full = self.workdir.join(&entry.relative);
            match snapshot_matches_disk(&full, &entry.kind) {
                Ok(true) => {}
                Ok(false) => ordered.push(entry),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(io::Error::new(
                            error.kind(),
                            format!(
                                "failed to inspect '{}' during rollback: {error}",
                                full.display()
                            ),
                        ));
                    }
                    ordered.push(entry);
                }
            }
        }
        // Clear deepest paths first so replacing a directory with a file does
        // not trip over children restored by an earlier entry. Keep going if
        // one locked path cannot be cleared so every other entry is still
        // restored; report the first failure afterwards.
        ordered.sort_by(|a, b| {
            b.relative
                .components()
                .count()
                .cmp(&a.relative.components().count())
                .then_with(|| a.relative.cmp(&b.relative))
        });
        for entry in &ordered {
            let full = self.workdir.join(&entry.relative);
            let result = (|| -> io::Result<()> {
                let metadata = match fs::symlink_metadata(&full) {
                    Ok(metadata) => metadata,
                    Err(error) if is_absent_path_error(&error) => return Ok(()),
                    Err(error) => {
                        return Err(io::Error::new(
                            error.kind(),
                            format!(
                                "failed to inspect '{}' during rollback: {error}",
                                full.display()
                            ),
                        ));
                    }
                };
                let is_plain_dir = metadata.is_dir()
                    && !metadata.file_type().is_symlink()
                    && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata);
                if is_plain_dir {
                    if matches!(entry.kind, SnapshotKind::Directory) {
                        return Ok(());
                    }
                    fs::remove_dir_all(&full).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "failed to clear directory '{}' during rollback: {error}",
                                full.display()
                            ),
                        )
                    })?;
                } else {
                    crate::utils::worktree_blob::remove_worktree_entry(&full).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!(
                                "failed to clear '{}' during rollback: {error}",
                                full.display()
                            ),
                        )
                    })?;
                }
                Ok(())
            })();
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }

        // Recreate shallowest paths first so parent directories exist before
        // their children are written. Keep going if one entry cannot be
        // recreated so the remaining files are restored before reporting the
        // first failure.
        ordered.sort_by(|a, b| {
            a.relative
                .components()
                .count()
                .cmp(&b.relative.components().count())
                .then_with(|| a.relative.cmp(&b.relative))
        });
        for entry in ordered {
            let full = self.workdir.join(&entry.relative);
            let result = (|| -> io::Result<()> {
                match &entry.kind {
                    SnapshotKind::Missing => {}
                    SnapshotKind::Directory => {
                        fs::create_dir_all(&full).map_err(|error| {
                            io::Error::new(
                                error.kind(),
                                format!(
                                    "failed to restore directory '{}' during rollback: {error}",
                                    full.display()
                                ),
                            )
                        })?;
                    }
                    SnapshotKind::File { bytes, permissions } => {
                        if let Some(parent) = full.parent() {
                            fs::create_dir_all(parent).map_err(|error| {
                                io::Error::new(
                                    error.kind(),
                                    format!(
                                        "failed to create parent for '{}' during rollback: {error}",
                                        full.display()
                                    ),
                                )
                            })?;
                        }
                        if let Ok(metadata) = fs::symlink_metadata(&full) {
                            let mut current_permissions = metadata.permissions();
                            if current_permissions.readonly() {
                                clear_readonly(&mut current_permissions);
                                fs::set_permissions(&full, current_permissions).map_err(|error| {
                                    io::Error::new(
                                        error.kind(),
                                        format!(
                                            "failed to clear read-only attribute on '{}' during rollback: {error}",
                                            full.display()
                                        ),
                                    )
                                })?;
                            }
                        }
                        // Restore the exact pre-mutation bytes; a leftover
                        // read-only target must not block the write.
                        fs::write(&full, bytes).map_err(|error| {
                            io::Error::new(
                                error.kind(),
                                format!(
                                    "failed to restore '{}' during rollback: {error}",
                                    full.display()
                                ),
                            )
                        })?;
                        fs::set_permissions(&full, permissions.clone()).map_err(|error| {
                            io::Error::new(
                                error.kind(),
                                format!(
                                    "failed to restore permissions for '{}' during rollback: {error}",
                                    full.display()
                                ),
                            )
                        })?;
                    }
                    SnapshotKind::Symlink { target, directory } => {
                        if let Some(parent) = full.parent() {
                            fs::create_dir_all(parent).map_err(|error| {
                                io::Error::new(
                                    error.kind(),
                                    format!(
                                        "failed to create parent for '{}' during rollback: {error}",
                                        full.display()
                                    ),
                                )
                            })?;
                        }
                        #[cfg(unix)]
                        {
                            let _ = directory;
                            std::os::unix::fs::symlink(target, &full).map_err(|error| {
                                io::Error::new(
                                    error.kind(),
                                    format!(
                                        "failed to restore symlink '{}' during rollback: {error}",
                                        full.display()
                                    ),
                                )
                            })?;
                        }
                        #[cfg(windows)]
                        {
                            let result = if *directory {
                                std::os::windows::fs::symlink_dir(target, &full)
                            } else {
                                std::os::windows::fs::symlink_file(target, &full)
                            };
                            result.map_err(|error| {
                                io::Error::new(
                                    error.kind(),
                                    format!(
                                        "failed to restore symlink '{}' during rollback: {error}",
                                        full.display()
                                    ),
                                )
                            })?;
                        }
                        #[cfg(not(any(unix, windows)))]
                        {
                            let _ = (target, directory);
                            return Err(io::Error::new(
                                io::ErrorKind::Unsupported,
                                format!("symlink rollback unavailable for '{}'", full.display()),
                            ));
                        }
                    }
                    SnapshotKind::Special => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("special file rollback unavailable for '{}'", full.display()),
                        ));
                    }
                }
                Ok(())
            })();
            if let Err(error) = result
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        let mut absent_parents: Vec<&PathBuf> = self.absent_parents.iter().collect();
        absent_parents.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| a.cmp(b))
        });
        for ancestor in absent_parents {
            let _ = fs::remove_dir(self.workdir.join(ancestor));
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn is_absent_path_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn snapshot_matches_disk(path: &Path, kind: &SnapshotKind) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if is_absent_path_error(&error) => {
            return Ok(matches!(kind, SnapshotKind::Missing));
        }
        Err(error) => return Err(error),
    };
    match kind {
        SnapshotKind::Missing => Ok(false),
        SnapshotKind::Directory => Ok(metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata)),
        SnapshotKind::File { bytes, permissions } => {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Ok(false);
            }
            if !permissions_equal(&metadata.permissions(), permissions) {
                return Ok(false);
            }
            Ok(fs::read(path).is_ok_and(|current| current == *bytes))
        }
        SnapshotKind::Symlink { target, .. } => {
            if !metadata.file_type().is_symlink()
                && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata)
            {
                return Ok(false);
            }
            Ok(fs::read_link(path).is_ok_and(|current| current == *target))
        }
        SnapshotKind::Special => Ok(!metadata.is_file()
            && !metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && !crate::utils::worktree_blob::metadata_is_directory_reparse(&metadata)),
    }
}

fn clear_readonly(permissions: &mut fs::Permissions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(not(unix))]
    {
        permissions.set_readonly(false);
    }
}

fn permissions_equal(current: &fs::Permissions, expected: &fs::Permissions) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        current.mode() == expected.mode()
    }
    #[cfg(not(unix))]
    {
        current.readonly() == expected.readonly()
    }
}

fn validate_relative(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "rollback path must be one normalized relative worktree path: {}",
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn rollback_restores_overwritten_deleted_and_created_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        fs::create_dir_all(workdir.join("nested")).expect("nested");
        fs::write(workdir.join("a.txt"), b"old-a").expect("write a");
        fs::write(workdir.join("nested/b.txt"), b"old-b").expect("write b");

        let snapshot = WorktreeRollback::capture(
            workdir,
            [
                PathBuf::from("a.txt"),
                PathBuf::from("nested/b.txt"),
                PathBuf::from("created.txt"),
            ],
        )
        .expect("capture snapshot");

        // Simulate a failed multi-file mutation: overwrite a, delete b, create c.
        fs::write(workdir.join("a.txt"), b"new-a").expect("overwrite a");
        fs::remove_file(workdir.join("nested/b.txt")).expect("remove b");
        fs::write(workdir.join("created.txt"), b"new-c").expect("create c");

        snapshot.rollback().expect("rollback");
        assert_eq!(fs::read(workdir.join("a.txt")).expect("read a"), b"old-a");
        assert_eq!(
            fs::read(workdir.join("nested/b.txt")).expect("read b"),
            b"old-b"
        );
        assert!(!workdir.join("created.txt").exists());
    }

    #[test]
    fn rollback_restores_readonly_file_content_and_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("readonly.txt");
        fs::write(&path, b"original").expect("write");
        let mut permissions = fs::metadata(&path).expect("metadata").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).expect("set readonly");

        let snapshot = WorktreeRollback::capture(dir.path(), [PathBuf::from("readonly.txt")])
            .expect("capture");
        let mut writable = fs::metadata(&path).expect("metadata").permissions();
        clear_readonly(&mut writable);
        fs::set_permissions(&path, writable).expect("clear readonly");
        fs::write(&path, b"changed").expect("overwrite");

        snapshot.rollback().expect("rollback");
        assert_eq!(fs::read(&path).expect("read"), b"original");
        assert!(
            fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .readonly()
        );
    }

    #[test]
    fn rollback_continues_after_one_entry_cannot_be_recreated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        fs::create_dir_all(workdir.join("a")).expect("create a");
        fs::create_dir_all(workdir.join("z")).expect("create z");
        fs::write(workdir.join("a").join("failing.txt"), b"old-a").expect("write a");
        fs::write(workdir.join("z").join("ok.txt"), b"old-z").expect("write z");

        let snapshot = WorktreeRollback::capture(
            workdir,
            [PathBuf::from("a/failing.txt"), PathBuf::from("z/ok.txt")],
        )
        .expect("capture");

        // Mutate both files, then replace the `a` directory with a regular file
        // so restoring `a/failing.txt` fails while `z/ok.txt` must still succeed.
        fs::write(workdir.join("a").join("failing.txt"), b"new-a").expect("overwrite a");
        fs::write(workdir.join("z").join("ok.txt"), b"new-z").expect("overwrite z");
        fs::remove_file(workdir.join("a").join("failing.txt")).expect("remove a");
        fs::remove_dir(workdir.join("a")).expect("remove a dir");
        fs::write(workdir.join("a"), b"blocker").expect("block a");

        let error = snapshot.rollback().expect_err("blocked entry must fail");
        assert!(
            error.to_string().contains("failing.txt"),
            "unexpected rollback error: {error}"
        );
        assert_eq!(
            fs::read(workdir.join("z").join("ok.txt")).expect("read z"),
            b"old-z",
            "rollback must keep restoring entries after one entry fails"
        );
    }

    #[test]
    fn capture_and_rollback_handle_child_path_blocked_by_regular_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        let blocker = workdir.join("dir");
        let child = blocker.join("file");
        fs::write(&blocker, b"old-dir-file").expect("write blocking file");

        let with_ancestor =
            WorktreeRollback::capture(workdir, [PathBuf::from("dir"), PathBuf::from("dir/file")])
                .expect("capture dir and blocked child");

        with_ancestor
            .rollback()
            .expect("untouched dir/file snapshot rollback");
        assert!(fs::metadata(&blocker).expect("metadata").is_file());
        assert_eq!(fs::read(&blocker).expect("read blocker"), b"old-dir-file");
        assert!(is_absent_path_error(
            &fs::symlink_metadata(&child).expect_err("child must remain blocked")
        ));

        fs::remove_file(&blocker).expect("remove blocking file");
        fs::create_dir(&blocker).expect("create dir");
        fs::write(&child, b"replacement").expect("write replacement child");

        with_ancestor
            .rollback()
            .expect("restore dir/file conflict pair");
        assert!(fs::metadata(&blocker).expect("metadata").is_file());
        assert_eq!(
            fs::read(&blocker).expect("read restored blocker"),
            b"old-dir-file"
        );
        assert!(is_absent_path_error(
            &fs::symlink_metadata(&child).expect_err("child must be cleared")
        ));

        let child_only = WorktreeRollback::capture(workdir, [PathBuf::from("dir/file")])
            .expect("capture blocked child alone");
        child_only
            .rollback()
            .expect("untouched child-only snapshot rollback");
        assert!(fs::metadata(&blocker).expect("metadata").is_file());

        fs::remove_file(&blocker).expect("remove blocking file");
        fs::create_dir(&blocker).expect("create dir again");
        fs::write(&child, b"replacement").expect("write replacement child");

        child_only
            .rollback()
            .expect("remove child created under former file");
        assert!(fs::metadata(&blocker).expect("metadata").is_dir());
        assert!(is_absent_path_error(
            &fs::symlink_metadata(&child).expect_err("child must be removed")
        ));
    }

    #[test]
    fn rollback_prunes_new_empty_parents_but_keeps_preexisting_empty_dirs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        let existing = workdir.join("existing");
        fs::create_dir(&existing).expect("create existing empty dir");

        let snapshot = WorktreeRollback::capture(
            workdir,
            [
                PathBuf::from("created/deep/missing.txt"),
                PathBuf::from("existing/missing.txt"),
            ],
        )
        .expect("capture missing entries");
        assert!(snapshot.absent_parents.contains(Path::new("created")));
        assert!(snapshot.absent_parents.contains(Path::new("created/deep")));
        assert!(!snapshot.absent_parents.contains(Path::new("existing")));

        fs::create_dir_all(workdir.join("created/deep")).expect("create new parents");
        fs::write(workdir.join("created/deep/missing.txt"), b"new")
            .expect("write new-parent child");
        fs::write(existing.join("missing.txt"), b"new").expect("write existing-parent child");

        snapshot.rollback().expect("rollback");
        assert!(!workdir.join("created").exists());
        assert!(existing.is_dir(), "pre-existing empty dir must remain");
        assert!(
            fs::read_dir(&existing)
                .expect("read existing dir")
                .next()
                .is_none(),
            "missing child must be cleared from pre-existing dir"
        );
    }

    #[cfg(unix)]
    #[test]
    fn special_file_is_snapshotted_without_reading_and_rollback_is_unsupported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        let socket = workdir.join("sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind unix socket");

        let snapshot = WorktreeRollback::capture(workdir, [PathBuf::from("sock")])
            .expect("capture special file");
        assert!(matches!(&snapshot.entries[0].kind, SnapshotKind::Special));
        snapshot
            .rollback()
            .expect("unchanged special file must match without rollback");

        drop(listener);
        fs::remove_file(&socket).expect("remove socket");
        fs::write(&socket, b"replacement").expect("write replacement");

        let error = snapshot
            .rollback()
            .expect_err("special file recreation must be unsupported");
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("sock"));
    }
}
