//! Shared status observation DTOs, pathname quoting, and worktree entry capture helpers.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use git_internal::{
    hash::ObjectHash,
    internal::{index::Index, object::tree::TreeItemMode},
};
use path_absolutize::Absolutize;

use crate::utils::util;

/// Snapshot of the repository worktree and process cwd for lexical status path projection.
///
/// Capturing once avoids repeated repository/ancestor discovery while preserving the lexical
/// semantics of `util::workdir_to_current`, `util::to_workdir_path`, and
/// `util::workdir_to_absolute`.
#[derive(Debug, Clone)]
pub struct WorkdirPathProjector {
    workdir: PathBuf,
    cwd: PathBuf,
    cwd_inside_workdir: bool,
    current_base_abs: PathBuf,
    workdir_abs: PathBuf,
}

fn absolutize_from(path: &Path, cwd: &Path) -> PathBuf {
    match path.absolutize_from(cwd) {
        Ok(absolutized) => absolutized.into_owned(),
        Err(_) => cwd.join(path),
    }
}

impl WorkdirPathProjector {
    pub fn capture() -> Self {
        Self::from_parts(util::working_dir(), util::cur_dir())
    }

    pub fn from_parts(workdir: PathBuf, cwd: PathBuf) -> Self {
        let workdir_abs = util::normalize_path_for_comparison(&absolutize_from(&workdir, &cwd));
        let cwd_abs = util::normalize_path_for_comparison(&absolutize_from(&cwd, &cwd));
        let cwd_inside_workdir = cwd_abs.starts_with(&workdir_abs);
        let current_base_abs = if cwd_inside_workdir {
            cwd_abs
        } else {
            workdir_abs.clone()
        };
        Self {
            workdir,
            cwd,
            cwd_inside_workdir,
            current_base_abs,
            workdir_abs,
        }
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn sort_base(&self) -> PathBuf {
        self.cwd
            .strip_prefix(&self.workdir)
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub fn to_absolute(&self, path: impl AsRef<Path>) -> PathBuf {
        self.workdir.join(path.as_ref())
    }

    pub fn to_current(&self, path: impl AsRef<Path>) -> PathBuf {
        let joined = self.workdir.join(path.as_ref());
        let path_abs = util::normalize_path_for_comparison(&absolutize_from(&joined, &self.cwd));
        match pathdiff::diff_paths(&path_abs, &self.current_base_abs) {
            Some(relative) if relative.as_os_str().is_empty() => PathBuf::from("."),
            Some(relative) => relative,
            None => util::to_relative(
                &joined,
                if self.cwd_inside_workdir {
                    &self.cwd
                } else {
                    &self.workdir
                },
            ),
        }
    }

    pub fn to_workdir(&self, path: impl AsRef<Path>) -> PathBuf {
        let path_abs =
            util::normalize_path_for_comparison(&absolutize_from(path.as_ref(), &self.cwd));
        match pathdiff::diff_paths(&path_abs, &self.workdir_abs) {
            Some(relative) if relative.as_os_str().is_empty() => PathBuf::from("."),
            Some(relative) => relative,
            None => util::to_relative(path.as_ref(), &self.workdir),
        }
    }
}

/// Flattened HEAD tree snapshot shared between status observation and bridge VCS ports.
#[derive(Debug, Clone)]
pub struct HeadTreeSnapshot {
    pub items: Vec<(PathBuf, ObjectHash, TreeItemMode)>,
}

/// path: to workdir
#[derive(Debug, Default, Clone)]
pub struct Changes {
    pub new: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    /// Detected renames: (source_path, target_path) pairs.
    pub renamed: Vec<(PathBuf, PathBuf)>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.new.is_empty()
            && self.modified.is_empty()
            && self.deleted.is_empty()
            && self.renamed.is_empty()
    }

    /// to relative path(to cur_dir)
    pub fn to_relative(&self) -> Changes {
        if self.is_empty() {
            self.clone()
        } else {
            self.to_relative_with(&WorkdirPathProjector::capture())
        }
    }

    /// to relative path(to cur_dir) using a pre-captured path projector
    pub fn to_relative_with(&self, projector: &WorkdirPathProjector) -> Changes {
        let mut change = self.clone();
        [&mut change.new, &mut change.modified, &mut change.deleted]
            .into_iter()
            .for_each(|paths| {
                *paths = paths
                    .iter()
                    .map(|path| normalize_status_path(projector.to_current(path)))
                    .collect();
            });
        change.renamed = change
            .renamed
            .into_iter()
            .map(|(old, new)| {
                (
                    normalize_status_path(projector.to_current(&old)),
                    normalize_status_path(projector.to_current(&new)),
                )
            })
            .collect();
        change
    }

    pub fn polymerization(&self) -> Vec<PathBuf> {
        let mut poly = self.new.clone();
        poly.extend(self.modified.clone());
        poly.extend(self.deleted.clone());
        poly.extend(self.renamed.iter().map(|(_, new)| new.clone()));
        poly
    }

    pub fn extend(&mut self, other: Changes) {
        self.new.extend(other.new);
        self.modified.extend(other.modified);
        self.deleted.extend(other.deleted);
        self.renamed.extend(other.renamed);
    }
}

/// Convert native relative separators to the `/` form used by status output.
fn normalize_status_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(
            crate::utils::index_path::normalize(path.to_string_lossy().as_ref()).into_owned(),
        )
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// A worktree entry's identity, metadata and content observed during status scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeStamp {
    pub identity: crate::utils::beneath::EntryIdentity,
    pub stat: crate::utils::beneath::RawLstat,
    pub digest: Option<String>,
    pub bytes: u64,
}

/// What the status scan observed for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedPath {
    /// The path does not exist at the scan.
    Absent,
    /// The path was read, with its identity, metadata and content digest.
    Observed(WorktreeStamp),
    /// The path changed while the scan read it, so the scan cannot describe it.
    Unstable,
}

/// Per-path observation of one status scan.
pub type WorktreeStamps = HashMap<PathBuf, ObservedPath>;

/// The digest of one worktree path in the write-fence row format.
pub fn worktree_content_digest(
    root: &std::fs::File,
    relative: &Path,
    remaining: &mut u64,
) -> io::Result<(String, u64)> {
    use std::io::Read;
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let metadata = match crate::utils::beneath::lstat_beneath(root, relative) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(("missing".into(), 0)),
        Err(error) => return Err(error),
    };
    let mode = metadata.mode;
    if metadata.is_symlink {
        let (target, first_read) =
            crate::utils::beneath::read_symlink_beneath_counted(root, relative);
        let read = if target.is_ok() {
            first_read.saturating_mul(2)
        } else {
            first_read
        };
        let over_budget = read > *remaining;
        *remaining = remaining.saturating_sub(read);
        if over_budget {
            return Err(io::Error::other("worktree content budget exceeded"));
        }
        let target = target?;
        return Ok((format!("symlink:{mode}:{}", sha256_hex(&target)), read));
    }
    if !metadata.is_file || metadata.len > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported or oversized worktree path",
        ));
    }
    let file = crate::utils::beneath::open_file_beneath_nonblocking(root, relative)?;
    let available = MAX_BYTES.min(*remaining);
    let mut bytes = Vec::new();
    let read_result = (&file).take(available + 1).read_to_end(&mut bytes);
    *remaining = remaining.saturating_sub(bytes.len() as u64);
    read_result.map_err(|error| io::Error::other(error.to_string()))?;
    if bytes.len() as u64 > available {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "oversized worktree path",
        ));
    }
    Ok((
        format!("file:{mode}:{}", sha256_hex(&bytes)),
        bytes.len() as u64,
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// Capture one entry without following links, and verify its identity did not
/// change while the metadata was read.
pub fn capture_worktree_stamp(
    root: &std::fs::File,
    path: &Path,
    remaining: &mut u64,
) -> io::Result<Option<WorktreeStamp>> {
    #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
    if crate::internal::bridge_test_seams::take_forced_capture_failure(path) {
        return Err(io::Error::other("injected capture failure"));
    }
    let Some((identity, stat)) = capture_worktree_entry(root, path)? else {
        return Ok(None);
    };
    let mut bytes = 0u64;
    let digest = if stat.is_dir {
        None
    } else {
        match worktree_content_digest(root, path, remaining) {
            Ok((digest, charged)) => {
                bytes = charged;
                Some(digest)
            }
            Err(_) => None,
        }
    };
    Ok(Some(WorktreeStamp {
        identity,
        stat,
        digest,
        bytes,
    }))
}

/// Capture one entry's identity and metadata without reading its content.
pub fn capture_worktree_entry(
    root: &std::fs::File,
    path: &Path,
) -> io::Result<
    Option<(
        crate::utils::beneath::EntryIdentity,
        crate::utils::beneath::RawLstat,
    )>,
> {
    #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
    if crate::internal::bridge_test_seams::take_forced_entry_failure(path) {
        return Err(io::Error::other("injected metadata capture failure"));
    }
    #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
    if crate::internal::bridge_test_seams::take_forced_vanishing_path(path) {
        return Ok(None);
    }
    let identity_before = match crate::utils::beneath::entry_identity_beneath(root, path) {
        Ok(identity) => identity,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let stat = crate::utils::beneath::lstat_beneath(root, path)?;
    let identity_after = crate::utils::beneath::entry_identity_beneath(root, path)?;
    if identity_before != identity_after {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "worktree entry changed while status captured its identity",
        ));
    }
    Ok(Some((identity_before, stat)))
}

/// Returns whether `path` is recorded as a gitlink/submodule entry (`0160000`) in `index`.
pub fn is_gitlink_index_entry(index: &Index, path: &str) -> bool {
    index
        .get(path, 0)
        .is_some_and(|entry| entry.mode == 0o160000)
}

/// Quote a pathname for text status output (`core.quotePath`).
pub fn quote_pathname(path: &Path, quote_path: bool) -> String {
    let bytes = quote_pathname_bytes(path, quote_path);
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            String::from_utf8(quote_pathname_bytes(path, true)).unwrap_or_else(|error| {
                // INVARIANT: the quote_path=true form octal-escapes every
                // byte >= 0x80, so it is pure ASCII and always valid UTF-8.
                String::from_utf8_lossy(error.as_bytes()).into_owned()
            })
        }
    }
}

/// Byte-faithful variant of [`quote_pathname`] for byte-oriented writers.
pub fn quote_pathname_bytes(path: &Path, quote_path: bool) -> Vec<u8> {
    #[cfg(unix)]
    let bytes: &[u8] = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    // Windows worktree paths arrive with native `\` separators, but status
    // output follows Git's repository-relative `/` spelling before C-quoting.
    #[cfg(windows)]
    let normalized =
        crate::utils::index_path::normalize(path.to_string_lossy().as_ref()).into_owned();
    #[cfg(windows)]
    let bytes: &[u8] = normalized.as_bytes();
    #[cfg(not(any(unix, windows)))]
    let display = path.display().to_string();
    #[cfg(not(any(unix, windows)))]
    let bytes: &[u8] = display.as_bytes();
    let needs_escape =
        |b: u8| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || (quote_path && b >= 0x80);
    if !bytes.iter().copied().any(needs_escape) {
        return bytes.to_vec();
    }
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + 8);
    out.push(b'"');
    for &b in bytes {
        match b {
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            _ if b < 0x20 || b == 0x7f || (quote_path && b >= 0x80) => {
                out.extend_from_slice(format!("\\{b:03o}").as_bytes());
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn quote_pathname_bytes_normalizes_windows_separators() {
        let path = Path::new(r"sub\dir\a.txt");
        assert_eq!(quote_pathname_bytes(path, false), b"sub/dir/a.txt");
        assert_eq!(quote_pathname(path, true), "sub/dir/a.txt");
    }

    #[cfg(windows)]
    #[test]
    fn relative_status_paths_use_forward_slashes() {
        assert_eq!(
            normalize_status_path(PathBuf::from(r"sub\dir\a.txt")).to_string_lossy(),
            "sub/dir/a.txt"
        );
        assert_eq!(
            normalize_status_path(PathBuf::from(r"sub\dir\")).to_string_lossy(),
            "sub/dir/"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn quote_pathname_bytes_keeps_literal_backslash_outside_windows() {
        let path = Path::new(r"sub\dir\a.txt");
        assert_eq!(quote_pathname_bytes(path, false), br#""sub\\dir\\a.txt""#);
    }

    fn synthetic_workdir() -> PathBuf {
        #[cfg(windows)]
        let root = PathBuf::from(r"C:\Repo");
        #[cfg(not(windows))]
        let root = PathBuf::from("/repo");
        root
    }

    #[test]
    fn projector_at_workdir_root_projects_relative_paths() {
        let root = synthetic_workdir();
        let projector = WorkdirPathProjector::from_parts(root.clone(), root);

        assert_eq!(projector.to_current(""), PathBuf::from("."));
        assert_eq!(projector.to_current("."), PathBuf::from("."));
        assert_eq!(projector.to_current("a/b.txt"), PathBuf::from("a/b.txt"));
        assert_eq!(projector.to_current("dir/"), PathBuf::from("dir"));
        assert_eq!(projector.to_workdir(""), PathBuf::from("."));
        assert_eq!(projector.to_workdir("."), PathBuf::from("."));
        assert_eq!(projector.to_workdir("a/b.txt"), PathBuf::from("a/b.txt"));
    }

    #[test]
    fn projector_from_nested_cwd_projects_in_both_directions() {
        let workdir = synthetic_workdir();
        let cwd = workdir.join("a");
        let projector = WorkdirPathProjector::from_parts(workdir, cwd);

        assert_eq!(projector.to_current("a/b.txt"), PathBuf::from("b.txt"));
        assert_eq!(
            projector.to_current("root.txt"),
            PathBuf::from("../root.txt")
        );
        assert_eq!(
            projector.to_workdir("../root.txt"),
            PathBuf::from("root.txt")
        );
        assert_eq!(projector.sort_base(), PathBuf::from("a"));
    }

    #[test]
    fn projector_keeps_external_worktree_paths_workdir_relative() {
        let base = synthetic_workdir();
        let workdir = base.join("worktree");
        let cwd = base.join("elsewhere");
        let projector = WorkdirPathProjector::from_parts(workdir, cwd);

        assert_eq!(
            projector.to_current("sub/file.txt"),
            PathBuf::from("sub/file.txt")
        );
        assert_eq!(projector.sort_base(), PathBuf::new());
    }

    #[test]
    fn changes_to_relative_with_projects_every_change_kind() {
        let workdir = synthetic_workdir();
        let cwd = workdir.join("sub");
        let projector = WorkdirPathProjector::from_parts(workdir, cwd);
        let changes = Changes {
            new: vec![PathBuf::from("sub/new.txt")],
            modified: vec![PathBuf::from("root-mod.txt")],
            deleted: vec![PathBuf::from("sub/deleted.txt")],
            renamed: vec![(
                PathBuf::from("root-old.txt"),
                PathBuf::from("sub/new-name.txt"),
            )],
        };

        let projected = changes.to_relative_with(&projector);
        assert_eq!(projected.new[0].to_string_lossy(), "new.txt");
        assert_eq!(projected.modified[0].to_string_lossy(), "../root-mod.txt");
        assert_eq!(projected.deleted[0].to_string_lossy(), "deleted.txt");
        assert_eq!(projected.renamed[0].0.to_string_lossy(), "../root-old.txt");
        assert_eq!(projected.renamed[0].1.to_string_lossy(), "new-name.txt");

        let empty = Changes::default().to_relative_with(&projector);
        assert!(empty.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn projector_normalizes_verbatim_prefix_and_drive_case() {
        let projector = WorkdirPathProjector::from_parts(
            PathBuf::from(r"\\?\C:\Repo"),
            PathBuf::from(r"c:\Repo\sub"),
        );

        assert_eq!(
            projector.to_current(r"sub\file.txt"),
            PathBuf::from("file.txt")
        );
        assert_eq!(
            projector.to_current("file.txt"),
            PathBuf::from(r"..\file.txt")
        );
        assert_eq!(
            projector.to_workdir("file.txt"),
            PathBuf::from(r"sub\file.txt")
        );
        assert_eq!(
            projector.to_workdir(r"..\root.txt"),
            PathBuf::from("root.txt")
        );
    }
}
