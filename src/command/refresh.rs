//! Shared index stat-refresh and executable-bit helpers (plan issues/479,
//! UI-02/UI-03).
//!
//! Both `add --refresh` and `update-index --refresh`/`--chmod` route through
//! this module so the stat-refresh decision and the mode flip have exactly one
//! implementation (GC-02).
//!
//! The refresh loop replicates git's `refresh_index` / `refresh_cache_ent`
//! semantics (`read-cache.c`, git 2.56): a candidate whose stat matches is
//! skipped (racy-clean entries are trusted, as in git); one whose stat changed
//! is re-hashed with the **correct blob hash** — unlike `git_internal`'s
//! `Index::refresh`, which stores the raw content hash — and either has its
//! stat fields refreshed (content still matches the staged blob) or is
//! reported as needing update (content/mode/type changed). Entries are never
//! given a hash that does not identify a real blob.

#[cfg(unix)]
use std::time::Duration;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use git_internal::internal::index::{Index, IndexEntry, Time};
#[cfg(unix)]
use git_internal::internal::object::blob::Blob;

use crate::utils::pathspec::PathspecSet;

/// Stat/refresh behavior switches shared by `add --refresh` (which renders its
/// own summary) and `update-index --refresh` (which renders git's
/// `needs update`/`needs merge` lines).
#[derive(Debug, Clone, Copy, Default)]
pub struct RefreshOptions {
    /// `-q`: suppress the `<path>: needs update` report and its exit code.
    /// Also suppress `<path>: needs merge`, but retain the unmerged exit code.
    pub quiet: bool,
    /// `--ignore-missing`: skip entries whose worktree file is gone.
    pub ignore_missing: bool,
    /// `--unmerged`: skip unmerged entries instead of reporting them.
    pub allow_unmerged: bool,
    /// `core.fileMode` (`true` on Unix by default): when enabled, an
    /// executable-bit-only change counts as "needs update" (git never
    /// silently syncs the mode during a refresh).
    pub file_mode: bool,
    /// `--really-refresh`: re-check entries marked assume-unchanged (`CE_VALID`)
    /// against the working tree instead of skipping them. When an
    /// assume-unchanged entry differs from the working tree, its `CE_VALID` bit
    /// is cleared and it is reported as needing update (matching Git's
    /// `REFRESH_IGNORE_CE_VALID`).
    pub ignore_valid: bool,
}

impl RefreshOptions {
    /// The switches `add --refresh` uses: never print per-file lines (add
    /// renders its own summary) and skip unmerged entries (its candidates come
    /// from the status diff, which has no unmerged stage-0 handling).
    pub fn for_add_refresh(file_mode: bool) -> Self {
        Self {
            quiet: true,
            allow_unmerged: true,
            file_mode,
            ..Self::default()
        }
    }
}

/// What one pass over the candidates observed.
#[derive(Debug, Default)]
pub struct RefreshReport {
    /// Entries whose stat fields were refreshed (content matches the blob).
    pub refreshed: Vec<PathBuf>,
    /// Entries whose content, mode or type changed: `<path>: needs update`.
    pub needs_update: Vec<PathBuf>,
    /// Worktree files that are missing: reported as `needs update` too, but
    /// tracked separately so `--ignore-missing` handling stays explicit.
    pub missing: Vec<PathBuf>,
    /// Unmerged paths: `<path>: needs merge` (suppressed under `-q`).
    pub needs_merge: Vec<PathBuf>,
    /// Every reportable path in candidate (index) order, so `update-index
    /// --refresh` can render `needs update`/`needs merge` lines interleaved
    /// exactly like git's `refresh_index`. `add --refresh` ignores it.
    pub events: Vec<(PathBuf, RefreshEventKind)>,
    /// Whether the pass should exit 1 (git's refresh contract).
    pub has_errors: bool,
}

/// The git-rendered kind of a refresh report line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshEventKind {
    /// `<path>: needs update` (content, mode, type change or missing file).
    NeedsUpdate,
    /// `<path>: needs merge` (unmerged entry).
    NeedsMerge,
    /// A missing worktree file (renders as `needs update`, tracked separately
    /// for `--ignore-missing` documentation).
    Missing,
}

/// Silently refresh the stat fields of tracked stage-0 entries whose worktree
/// content still matches the staged blob — the stat side effect Git's staging
/// paths have and Libra's content-based status diff skips.
///
/// Git's `add <pathspec>` (`add_to_index`), `add -u`/`-A` and `commit -a`
/// (`add_files_to_cache`, which walks `diff-files`) re-record the stat data of
/// every matched tracked path whose stat changed but whose content did not.
/// Libra's staging loops only see content changes, so without this pass such
/// an entry stays stat-dirty and the stat-based plumbing (`diff-files`,
/// `diff-index`) keeps reporting it as `M` with an all-zero worktree OID right
/// after `add`/`commit -a` (issues/479 TC-0044, t3700#24; #660).
///
/// Boundary conditions:
/// - `pathspecs` limits the candidates; `None` means every tracked path
///   (`commit -a`).
/// - Paths in `exclude` (the ones the caller just staged or failed to stage)
///   are skipped: they already carry fresh stat data or must stay untouched.
/// - Intent-to-add placeholders are skipped; their content write belongs to
///   the staging loop (WT-07).
/// - Unmerged, skip-worktree, missing and content-changed entries are left
///   alone and never reported (`quiet` + `allow_unmerged` + `ignore_missing`).
/// - Like every `refresh_candidates` pass, each stage-0 candidate loses a stale
///   assume-unchanged (`CE_VALID`) bit (issues/637).
/// - Racily clean candidates are smudged (Git's `ce_smudge_racily_clean_entry`):
///   a candidate whose cached stat still matches the worktree but whose mtime
///   is not strictly older than `index_file_mtime` (the index file's mtime when
///   the caller loaded it; `None` trusts nothing) is content-checked, and when
///   the content differs from the staged blob — or cannot be read — its stat is
///   zeroed. Saving the index advances its mtime, which would otherwise turn
///   such an entry's racy uncertainty into trust and hide a same-size edit made
///   within the timestamp granularity.
///
/// Returns what changed; the caller saves the index when
/// [`UnchangedRefresh::index_changed`] is true.
pub fn refresh_unchanged_tracked(
    index: &mut Index,
    pathspecs: Option<&PathspecSet>,
    exclude: &[PathBuf],
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<SystemTime>,
) -> UnchangedRefresh {
    match try_refresh_unchanged_tracked(
        index,
        pathspecs,
        exclude,
        workdir,
        file_mode,
        index_file_mtime,
        false,
    ) {
        Ok(outcome) => outcome,
        Err(_) => {
            if injected_stat_refresh_mode().is_some() {
                return UnchangedRefresh::default();
            }
            // Infallible legacy wrapper: when a real I/O error aborts the
            // fail-closed pass (for example an unreadable racily-clean file
            // under R2-P1-1), fall back to smudging untrusted racy entries so
            // `add`/`commit` callers that use the legacy infallible helper
            // never turn uncertainty into trust.
            let exclude_set: std::collections::HashSet<&Path> =
                exclude.iter().map(PathBuf::as_path).collect();
            let candidates: Vec<PathBuf> = index
                .tracked_entries(0)
                .into_iter()
                .filter(|entry| !entry.flags.intent_to_add)
                .map(|entry| PathBuf::from(&entry.name))
                .filter(|path| !exclude_set.contains(path.as_path()))
                .filter(|path| pathspecs.is_none_or(|specs| specs.matches_path(path)))
                .collect();
            let smudged: Vec<PathBuf> = candidates
                .iter()
                .filter(|path| smudge_if_racily_modified(index, path, workdir, index_file_mtime))
                .cloned()
                .collect();
            let index_changed = !smudged.is_empty();
            UnchangedRefresh {
                refreshed: Vec::new(),
                smudged,
                index_changed,
            }
        }
    }
}

fn is_non_regular_probe_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(
            err.raw_os_error(),
            Some(libc::ELOOP | libc::EISDIR | libc::ENOTDIR | libc::ENXIO)
        )
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

#[cfg(unix)]
fn is_ancestor_symlink_or_non_dir_error(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
}

#[cfg(unix)]
fn unix_stat_times(st: &libc::stat) -> (SystemTime, SystemTime) {
    let ctime = SystemTime::UNIX_EPOCH
        + Duration::new(st.st_ctime.max(0) as u64, st.st_ctime_nsec.max(0) as u32);
    let mtime = SystemTime::UNIX_EPOCH
        + Duration::new(st.st_mtime.max(0) as u64, st.st_mtime_nsec.max(0) as u32);
    (ctime, mtime)
}

#[cfg(unix)]
fn unix_stat_matches_entry(st: &libc::stat, index: &Index, name: &str) -> bool {
    let Some(entry) = index.get(name, 0) else {
        return false;
    };
    if st.st_size as u32 != entry.size {
        return false;
    }
    let (disk_ctime, disk_mtime) = unix_stat_times(st);
    entry.ctime == Time::from_system_time(disk_ctime)
        && entry.mtime == Time::from_system_time(disk_mtime)
        && entry.dev == st.st_dev as u32
        && entry.ino == st.st_ino as u32
        && entry.uid == st.st_uid
        && entry.gid == st.st_gid
}

#[cfg(unix)]
fn unix_stat_index_entry(
    name: String,
    hash: git_internal::hash::ObjectHash,
    mode: u32,
    st: &libc::stat,
) -> IndexEntry {
    let (disk_ctime, disk_mtime) = unix_stat_times(st);
    let mut entry = IndexEntry::new_from_blob(name, hash, st.st_size as u32);
    entry.mode = mode;
    entry.ctime = Time::from_system_time(disk_ctime);
    entry.mtime = Time::from_system_time(disk_mtime);
    entry.dev = st.st_dev as u32;
    entry.ino = st.st_ino as u32;
    entry.uid = st.st_uid;
    entry.gid = st.st_gid;
    entry
}

#[cfg(unix)]
struct DirFd {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl DirFd {
    fn from_dup(fd: std::os::fd::RawFd) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates an open fd with CLOEXEC set.
        let duped = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if duped < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `duped` is a newly created valid fd owned exclusively by this `OwnedFd`.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(duped) };
        Ok(Self { fd: owned })
    }

    fn open_subdir_nofollow(&self, comp: &std::ffi::CStr) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid directory fd and `comp` is NUL-terminated.
        let child = unsafe { libc::openat(self.fd.as_raw_fd(), comp.as_ptr(), flags) };
        if child < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `child` is a newly opened fd owned exclusively by this `OwnedFd`.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(child) };
        Ok(Self { fd: owned })
    }

    fn fstatat_nofollow(&self, leaf: &std::ffi::CStr) -> io::Result<libc::stat> {
        use std::os::fd::AsRawFd;

        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `self.fd` is a valid directory fd, `leaf` is NUL-terminated, and
        // `st.as_mut_ptr()` points to writable `libc::stat` storage.
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                leaf.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    fn readlinkat(&self, leaf: &std::ffi::CStr) -> io::Result<Vec<u8>> {
        use std::os::fd::AsRawFd;

        let mut cap = 256usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `self.fd` is a valid directory fd, `leaf` is NUL-terminated,
            // and `buf` has `cap` writable bytes.
            let n = unsafe {
                libc::readlinkat(
                    self.fd.as_raw_fd(),
                    leaf.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < cap {
                buf.truncate(n);
                return Ok(buf);
            }
            cap = cap.saturating_mul(2);
            if cap > 16 * 1024 * 1024 {
                return Err(io::Error::other("symlink target exceeds maximum length"));
            }
        }
    }

    fn open_regular_nofollow(&self, leaf: &std::ffi::CStr) -> io::Result<fs::File> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid directory fd and `leaf` is NUL-terminated.
        let fd = unsafe { libc::openat(self.fd.as_raw_fd(), leaf.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a newly opened descriptor owned exclusively by `fs::File`.
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

#[cfg(unix)]
fn os_str_to_cstring(s: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component contains interior NUL byte",
        )
    })
}

#[cfg(unix)]
fn open_parent_dir_nofollow(root: &fs::File, rel: &Path) -> io::Result<(DirFd, std::ffi::CString)> {
    use std::{os::fd::AsRawFd, path::Component};

    let mut comps = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => comps.push(os_str_to_cstring(part)?),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refresh path must be a normalized worktree-relative path",
                ));
            }
        }
    }
    let Some(leaf) = comps.pop() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refresh path has no final component",
        ));
    };
    let mut dir = DirFd::from_dup(root.as_raw_fd())?;
    for parent_comp in &comps {
        dir = dir.open_subdir_nofollow(parent_comp)?;
    }
    Ok((dir, leaf))
}

fn check_non_unix_no_symlink_components(
    workdir: &Path,
    rel: &Path,
    name: &str,
) -> io::Result<bool> {
    use std::path::Component;

    let mut cur = workdir.to_path_buf();
    let mut saw_any = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                saw_any = true;
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(io::Error::other(format!(
                                "symlink path component rejected on non-Unix: {name}"
                            )));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                    Err(err) => return Err(err),
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refresh path must be a normalized worktree-relative path",
                ));
            }
        }
    }
    Ok(saw_any)
}

#[cfg(unix)]
fn simulate_non_unix_symlink_rejection() -> bool {
    std::env::var_os("LIBRA_TEST").is_some()
        && std::env::var_os("LIBRA_TEST_REFRESH_SIMULATE_NON_UNIX")
            .is_some_and(|value| !value.is_empty() && value != "0")
}

fn injected_stat_refresh_mode() -> Option<String> {
    std::env::var_os("LIBRA_TEST")?;
    let mode = std::env::var_os("LIBRA_TEST_RESET_FAIL_STAT_REFRESH")?;
    let mode = mode.to_string_lossy().into_owned();
    if mode.is_empty() || mode == "0" {
        None
    } else {
        Some(mode)
    }
}

struct RefreshBeneathError {
    message: String,
    io_error: io::Error,
}

impl RefreshBeneathError {
    fn new(message: String, io_error: io::Error) -> Self {
        Self { message, io_error }
    }
}

/// Core descriptor-relative, index-mode no-follow stat refresh shared by
/// [`refresh_unchanged_tracked_beneath`] and [`try_refresh_unchanged_tracked`]
/// (`issues/660` I660-11).
#[allow(clippy::too_many_arguments)]
fn refresh_unchanged_tracked_core(
    index: &mut Index,
    pathspecs: Option<&PathspecSet>,
    exclude: &[PathBuf],
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<SystemTime>,
    preserve_assume_valid: bool,
    honor_failpoint: bool,
) -> Result<UnchangedRefresh, RefreshBeneathError> {
    #[cfg(not(unix))]
    let _ = file_mode;
    let root = crate::utils::beneath::open_root(workdir).map_err(|err| {
        let msg = format!("failed to open working directory: {err}");
        RefreshBeneathError::new(msg, err)
    })?;
    let exclude_set: std::collections::HashSet<&Path> =
        exclude.iter().map(PathBuf::as_path).collect();
    let candidates: Vec<(String, u32, git_internal::hash::ObjectHash, bool, bool)> = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| !entry.flags.intent_to_add)
        .filter(|entry| {
            ![1u8, 2, 3]
                .iter()
                .any(|stage| index.get(&entry.name, *stage).is_some())
        })
        .filter(|entry| !exclude_set.contains(Path::new(&entry.name)))
        .filter(|entry| pathspecs.is_none_or(|specs| specs.matches_path(Path::new(&entry.name))))
        .map(|entry| {
            (
                entry.name.clone(),
                entry.mode,
                entry.hash,
                entry.flags.skip_worktree,
                entry.flags.assume_valid,
            )
        })
        .collect();

    let fail_mode = if honor_failpoint {
        injected_stat_refresh_mode()
    } else {
        None
    };

    let mut cleared_assume_valid = false;
    let mut refreshed = Vec::new();
    let mut smudged = Vec::new();

    for (name, mode, hash, skip_worktree, assume_valid) in candidates {
        if preserve_assume_valid {
            if assume_valid {
                continue;
            }
        } else if assume_valid {
            cleared_assume_valid = true;
            crate::utils::index_ext::clear_assume_valid(index, &name, 0);
        }
        if skip_worktree {
            continue;
        }
        if fail_mode.as_deref() == Some("stat") {
            let err = io::Error::other("injected stat refresh failure (stat)");
            return Err(RefreshBeneathError::new(
                format!("failed to stat {name}: {err}"),
                err,
            ));
        }

        let rel = Path::new(&name);
        let entry_type = mode & 0o170000;

        #[cfg(unix)]
        {
            if honor_failpoint && simulate_non_unix_symlink_rejection() {
                match check_non_unix_no_symlink_components(workdir, rel, &name) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(err) => {
                        return Err(RefreshBeneathError::new(
                            format!("failed to stat {name}: {err}"),
                            err,
                        ));
                    }
                }
            }
            let (parent_dir, leaf) = match open_parent_dir_nofollow(&root, rel) {
                Ok(pair) => pair,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.kind() == io::ErrorKind::InvalidInput
                        || is_ancestor_symlink_or_non_dir_error(&err) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(RefreshBeneathError::new(
                        format!("failed to stat {name}: {err}"),
                        err,
                    ));
                }
            };

            if entry_type == 0o160000 {
                if let Err(err) = parent_dir.fstatat_nofollow(&leaf)
                    && err.kind() != io::ErrorKind::NotFound
                    && err.kind() != io::ErrorKind::NotADirectory
                    && !is_non_regular_probe_error(&err)
                {
                    return Err(RefreshBeneathError::new(
                        format!("failed to stat {name}: {err}"),
                        err,
                    ));
                }
                continue;
            }

            if entry_type == 0o120000 {
                let st = match parent_dir.fstatat_nofollow(&leaf) {
                    Ok(st) => st,
                    Err(err)
                        if err.kind() == io::ErrorKind::NotFound
                            || err.kind() == io::ErrorKind::InvalidInput
                            || err.kind() == io::ErrorKind::NotADirectory
                            || is_non_regular_probe_error(&err) =>
                    {
                        continue;
                    }
                    Err(err) => {
                        return Err(RefreshBeneathError::new(
                            format!("failed to stat symlink {name}: {err}"),
                            err,
                        ));
                    }
                };
                if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK {
                    continue;
                }
                let (_disk_ctime, disk_mtime) = unix_stat_times(&st);
                if !unix_stat_matches_entry(&st, index, &name) {
                    if fail_mode.as_deref() == Some("content") {
                        let err = io::Error::other("injected stat refresh failure (content)");
                        return Err(RefreshBeneathError::new(
                            format!("failed to read symlink {name}: {err}"),
                            err,
                        ));
                    }
                    let target_bytes = match parent_dir.readlinkat(&leaf) {
                        Ok(bytes) => bytes,
                        Err(err)
                            if err.kind() == io::ErrorKind::NotFound
                                || err.kind() == io::ErrorKind::InvalidInput
                                || err.kind() == io::ErrorKind::NotADirectory
                                || is_non_regular_probe_error(&err) =>
                        {
                            continue;
                        }
                        Err(err) => {
                            return Err(RefreshBeneathError::new(
                                format!("failed to read symlink {name}: {err}"),
                                err,
                            ));
                        }
                    };
                    let actual = Blob::from_content_bytes(target_bytes).id;
                    if actual == hash {
                        let entry = unix_stat_index_entry(name.clone(), hash, mode, &st);
                        crate::utils::index_ext::update_preserving_flags(index, entry);
                        refreshed.push(PathBuf::from(&name));
                    }
                } else {
                    let trusted = index_file_mtime.is_some_and(|snapshot| disk_mtime < snapshot);
                    if !trusted {
                        if fail_mode.as_deref() == Some("racy") {
                            let err = io::Error::other("injected stat refresh failure (racy)");
                            return Err(RefreshBeneathError::new(
                                format!("failed to read symlink {name}: {err}"),
                                err,
                            ));
                        }
                        let target_bytes = match parent_dir.readlinkat(&leaf) {
                            Ok(bytes) => bytes,
                            Err(err)
                                if err.kind() == io::ErrorKind::NotFound
                                    || err.kind() == io::ErrorKind::InvalidInput
                                    || err.kind() == io::ErrorKind::NotADirectory
                                    || is_non_regular_probe_error(&err) =>
                            {
                                continue;
                            }
                            Err(err) => {
                                return Err(RefreshBeneathError::new(
                                    format!("failed to read symlink {name}: {err}"),
                                    err,
                                ));
                            }
                        };
                        let actual = Blob::from_content_bytes(target_bytes).id;
                        if actual != hash {
                            let mut entry =
                                IndexEntry::new_from_blob(name.clone(), hash, st.st_size as u32);
                            entry.mode = mode;
                            crate::utils::index_ext::update_preserving_flags(index, entry);
                            smudged.push(PathBuf::from(&name));
                        }
                    }
                }
                continue;
            }

            let mut file = match parent_dir.open_regular_nofollow(&leaf) {
                Ok(file) => file,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.kind() == io::ErrorKind::InvalidInput
                        || err.kind() == io::ErrorKind::NotADirectory
                        || is_non_regular_probe_error(&err) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(RefreshBeneathError::new(
                        format!("failed to open {name}: {err}"),
                        err,
                    ));
                }
            };
            let metadata = file.metadata().map_err(|err| {
                RefreshBeneathError::new(format!("failed to stat {name}: {err}"), err)
            })?;
            if !metadata.is_file() {
                continue;
            }
            if file_mode {
                let disk_exec = is_executable(&metadata);
                if disk_exec != (mode & 0o111 != 0) {
                    continue;
                }
            }

            if !stat_matches(&metadata, index, &name) {
                if fail_mode.as_deref() == Some("content") {
                    let err = io::Error::other("injected stat refresh failure (content)");
                    return Err(RefreshBeneathError::new(
                        format!("failed to read {name}: {err}"),
                        err,
                    ));
                }
                let actual = crate::command::calc_regular_file_blob_hash_from_file(
                    &mut file, workdir, &root, rel,
                )
                .map_err(|err| {
                    RefreshBeneathError::new(format!("failed to read {name}: {err}"), err)
                })?;
                if actual == Some(hash) {
                    let mut entry = IndexEntry::new(&metadata, hash, name.clone());
                    entry.mode = mode;
                    crate::utils::index_ext::update_preserving_flags(index, entry);
                    refreshed.push(PathBuf::from(&name));
                }
            } else {
                let trusted = match (metadata.modified(), index_file_mtime) {
                    (Ok(mtime), Some(snapshot)) => mtime < snapshot,
                    _ => false,
                };
                if !trusted {
                    if fail_mode.as_deref() == Some("racy") {
                        let err = io::Error::other("injected stat refresh failure (racy)");
                        return Err(RefreshBeneathError::new(
                            format!("failed to read {name}: {err}"),
                            err,
                        ));
                    }
                    let actual = crate::command::calc_regular_file_blob_hash_from_file(
                        &mut file, workdir, &root, rel,
                    )
                    .map_err(|err| {
                        RefreshBeneathError::new(format!("failed to read {name}: {err}"), err)
                    })?;
                    if actual != Some(hash) {
                        let mut entry = IndexEntry::new(&metadata, hash, name.clone());
                        entry.mode = mode;
                        let zero = || Time::from_system_time(SystemTime::UNIX_EPOCH);
                        entry.ctime = zero();
                        entry.mtime = zero();
                        entry.dev = 0;
                        entry.ino = 0;
                        entry.uid = 0;
                        entry.gid = 0;
                        crate::utils::index_ext::update_preserving_flags(index, entry);
                        smudged.push(PathBuf::from(&name));
                    }
                }
            }
        }

        #[cfg(not(unix))]
        {
            match check_non_unix_no_symlink_components(workdir, rel, &name) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(err) => {
                    return Err(RefreshBeneathError::new(
                        format!("failed to stat {name}: {err}"),
                        err,
                    ));
                }
            }
            if entry_type == 0o160000 || entry_type == 0o120000 {
                continue;
            }
            let mut file = match crate::utils::beneath::open_file_beneath_nonblocking(&root, rel) {
                Ok(file) => file,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound
                        || err.kind() == io::ErrorKind::InvalidInput
                        || err.kind() == io::ErrorKind::NotADirectory
                        || is_non_regular_probe_error(&err) =>
                {
                    continue;
                }
                Err(err) => {
                    return Err(RefreshBeneathError::new(
                        format!("failed to open {name}: {err}"),
                        err,
                    ));
                }
            };
            let metadata = file.metadata().map_err(|err| {
                RefreshBeneathError::new(format!("failed to stat {name}: {err}"), err)
            })?;
            if !metadata.is_file() {
                continue;
            }
            if !stat_matches(&metadata, index, &name) {
                if fail_mode.as_deref() == Some("content") {
                    let err = io::Error::other("injected stat refresh failure (content)");
                    return Err(RefreshBeneathError::new(
                        format!("failed to read {name}: {err}"),
                        err,
                    ));
                }
                let actual = crate::command::calc_regular_file_blob_hash_from_file(
                    &mut file, workdir, &root, rel,
                )
                .map_err(|err| {
                    RefreshBeneathError::new(format!("failed to read {name}: {err}"), err)
                })?;
                if actual == Some(hash) {
                    let mut entry = IndexEntry::new(&metadata, hash, name.clone());
                    entry.mode = mode;
                    crate::utils::index_ext::update_preserving_flags(index, entry);
                    refreshed.push(PathBuf::from(&name));
                }
            } else {
                let trusted = match (metadata.modified(), index_file_mtime) {
                    (Ok(mtime), Some(snapshot)) => mtime < snapshot,
                    _ => false,
                };
                if !trusted {
                    if fail_mode.as_deref() == Some("racy") {
                        let err = io::Error::other("injected stat refresh failure (racy)");
                        return Err(RefreshBeneathError::new(
                            format!("failed to read {name}: {err}"),
                            err,
                        ));
                    }
                    let actual = crate::command::calc_regular_file_blob_hash_from_file(
                        &mut file, workdir, &root, rel,
                    )
                    .map_err(|err| {
                        RefreshBeneathError::new(format!("failed to read {name}: {err}"), err)
                    })?;
                    if actual != Some(hash) {
                        let mut entry = IndexEntry::new(&metadata, hash, name.clone());
                        entry.mode = mode;
                        let zero = || Time::from_system_time(SystemTime::UNIX_EPOCH);
                        entry.ctime = zero();
                        entry.mtime = zero();
                        entry.dev = 0;
                        entry.ino = 0;
                        entry.uid = 0;
                        entry.gid = 0;
                        crate::utils::index_ext::update_preserving_flags(index, entry);
                        smudged.push(PathBuf::from(&name));
                    }
                }
            }
        }
    }

    let index_changed = cleared_assume_valid || !refreshed.is_empty() || !smudged.is_empty();
    Ok(UnchangedRefresh {
        refreshed,
        smudged,
        index_changed,
    })
}

/// Fallible, index-mode no-follow stat refresh helper (`issues/660` I660-02 /
/// I660-11).
///
/// - On Unix, traverses ancestor directories via pinned `DirFd` + `O_NOFOLLOW`
///   (skipping entries whose ancestor directory was replaced by a symlink).
///   Final components are handled according to their index mode: `120000` uses
///   `fstatat(AT_SYMLINK_NOFOLLOW)` + `readlinkat` without following; regular
///   entries use `openat(O_NOFOLLOW)` and refuse to follow an unexpected final
///   symlink, reading content (including LFS) directly from the opened fd.
/// - On non-Unix platforms lacking `O_NOFOLLOW` descriptor traversal, any
///   symlink path component (ancestor or final) fails closed with `Err`.
/// - Missing entries (`NotFound`) are skipped; non-`NotFound` I/O errors fail
///   closed without zeroing stat.
/// - When `preserve_assume_valid` is true, entries marked `assume_valid`
///   (`CE_VALID`) are preserved untouched rather than cleared.
pub(crate) fn try_refresh_unchanged_tracked(
    index: &mut Index,
    pathspecs: Option<&PathspecSet>,
    exclude: &[PathBuf],
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<SystemTime>,
    preserve_assume_valid: bool,
) -> io::Result<UnchangedRefresh> {
    refresh_unchanged_tracked_core(
        index,
        pathspecs,
        exclude,
        workdir,
        file_mode,
        index_file_mtime,
        preserve_assume_valid,
        true,
    )
    .map_err(|err| io::Error::new(err.io_error.kind(), err.message))
}

/// Descriptor-relative variant of [`refresh_unchanged_tracked`] that opens
/// `workdir` once via [`crate::utils::beneath::open_root`] and stats/hashes
/// each candidate directly from its opened descriptor (no pathname reopens or
/// TOCTOU window between preflight probe and content read).
///
/// Missing entries and entry-type changes (e.g. regular file replaced by
/// symlink/directory/special file) are skipped silently like
/// [`refresh_unchanged_tracked`]; unexpected I/O or permission errors while
/// opening, stating, or reading a tracked entry fail closed with `Err`.
pub fn refresh_unchanged_tracked_beneath(
    index: &mut Index,
    workdir: &Path,
    file_mode: bool,
    index_file_mtime: Option<SystemTime>,
) -> Result<UnchangedRefresh, String> {
    refresh_unchanged_tracked_core(
        index,
        None,
        &[],
        workdir,
        file_mode,
        index_file_mtime,
        false,
        false,
    )
    .map_err(|err| err.message)
}

/// Outcome of [`refresh_unchanged_tracked`].
#[derive(Debug, Default)]
pub struct UnchangedRefresh {
    /// Entries whose stat was re-recorded because their content still matches.
    pub refreshed: Vec<PathBuf>,
    /// Racily clean entries whose content differs; their stat was zeroed.
    pub smudged: Vec<PathBuf>,
    /// Whether the in-memory index differs from the loaded one (refreshed or
    /// smudged entries, or a cleared stale `CE_VALID` bit).
    pub index_changed: bool,
}

/// Smudge one stage-0 entry whose cached stat matches the worktree but cannot
/// be trusted against `index_file_mtime`, when its content differs from the
/// staged blob or cannot be read. Returns whether the entry was smudged.
///
/// Unmerged, skip-worktree and missing paths, entries whose type or stat
/// already differs (those are left for the content-change paths), and entries
/// older than the index snapshot are never touched.
fn smudge_if_racily_modified(
    index: &mut Index,
    path: &Path,
    workdir: &Path,
    index_file_mtime: Option<SystemTime>,
) -> bool {
    let Some(name) = path.to_str() else {
        return false;
    };
    if [1u8, 2, 3]
        .iter()
        .any(|stage| index.get(name, *stage).is_some())
    {
        return false;
    }
    let Some((mode, hash, skip_worktree)) = index
        .get(name, 0)
        .map(|entry| (entry.mode, entry.hash, entry.flags.skip_worktree))
    else {
        return false;
    };
    if skip_worktree {
        return false;
    }
    let absolute = workdir.join(path);
    let Ok(metadata) = fs::symlink_metadata(&absolute) else {
        return false;
    };
    if !stat_matches(&metadata, index, name) {
        return false;
    }
    let trusted = match (metadata.modified(), index_file_mtime) {
        (Ok(mtime), Some(snapshot)) => mtime < snapshot,
        _ => false,
    };
    if trusted {
        return false;
    }
    if matches!(crate::command::calc_file_blob_hash(&absolute), Ok(actual) if actual == hash) {
        return false;
    }
    let mut smudged = IndexEntry::new(&metadata, hash, name.to_string());
    smudged.mode = mode;
    let zero = || git_internal::internal::index::Time::from_system_time(std::time::UNIX_EPOCH);
    smudged.ctime = zero();
    smudged.mtime = zero();
    smudged.dev = 0;
    smudged.ino = 0;
    smudged.uid = 0;
    smudged.gid = 0;
    crate::utils::index_ext::update_preserving_flags(index, smudged);
    true
}

/// Restrict `files` to entries that fall under at least one pathspec.
/// Extracted from `add` so `add --refresh` and `update-index --refresh` share
/// one candidate filter.
pub fn filter_refresh_candidates(files: &[PathBuf], pathspecs: &PathspecSet) -> Vec<PathBuf> {
    files
        .iter()
        .filter(|file| pathspecs.matches_path(file.as_path()))
        .cloned()
        .collect()
}

/// Refresh the stat fields of every candidate whose working-tree content still
/// matches its staged blob, and classify the rest. The caller renders
/// `needs_update` / `missing` / `needs_merge` and decides the exit code.
///
/// Boundary conditions:
/// - Unmerged paths (any stage-1/2/3 entry) are reported once unless quiet and
///   never refreshed; quiet retains their error status, while `--unmerged`
///   skips them silently.
/// - Skip-worktree entries are skipped silently, as git's
///   `refresh_cache_ent` does.
/// - A missing worktree file is reported unless `ignore_missing` is set.
/// - Entry-type changes (file ↔ symlink) always count as needs-update; an
///   executable-bit change counts only under `file_mode` (git's trust-mode).
/// - The refreshed entry keeps its staged mode, hash and extended flags; only
///   the stat fields follow the worktree.
/// - Every stage-0 candidate loses a stale assume-unchanged (`CE_VALID`) bit,
///   whatever the outcome (issues/637). Libra has no assume-unchanged
///   semantics, so the bit can only be a leftover from git-internal <= 0.10.3;
///   Git would keep it here and keep skipping the worktree stat.
pub fn refresh_candidates(
    index: &mut Index,
    candidates: &[PathBuf],
    workdir: &Path,
    options: &RefreshOptions,
) -> RefreshReport {
    let mut report = RefreshReport::default();
    for candidate in candidates {
        let Some(name) = candidate.to_str() else {
            continue;
        };
        // Unmerged: stages 1-3 exist. Report once, never refresh (git's
        // refresh_index skips the whole path's entries after the stage-1
        // report).
        if [1u8, 2, 3]
            .iter()
            .any(|stage| index.get(name, *stage).is_some())
        {
            if options.allow_unmerged {
                continue;
            }
            if !options.quiet {
                report.needs_merge.push(candidate.clone());
                report
                    .events
                    .push((candidate.clone(), RefreshEventKind::NeedsMerge));
            }
            // `-q` hides the diagnostic, not the unmerged failure itself.
            report.has_errors = true;
            continue;
        }
        // Snapshot the stage-0 fields; `IndexEntry` is not `Clone`, and the
        // refresh decision must not hold the index borrow while hashing.
        let Some((mode, hash, skip_worktree, assume_valid)) = index.get(name, 0).map(|entry| {
            (
                entry.mode,
                entry.hash,
                entry.flags.skip_worktree,
                entry.flags.assume_valid,
            )
        }) else {
            continue;
        };
        if skip_worktree {
            // CE_SKIP_WORKTREE: the user promised the worktree copy is good.
            continue;
        }
        if assume_valid && !options.ignore_valid {
            // CE_VALID (`--assume-unchanged`): `--refresh` trusts the entry
            // without touching the working tree or clearing the bit; only
            // `--really-refresh` (`ignore_valid = true`) re-checks it.
            continue;
        }

        let absolute = workdir.join(candidate);
        let metadata = match fs::symlink_metadata(&absolute) {
            Ok(metadata) => metadata,
            Err(_) => {
                if options.ignore_missing {
                    continue;
                }
                if assume_valid {
                    crate::utils::index_ext::clear_assume_valid(index, name, 0);
                }
                if !options.quiet {
                    report.missing.push(candidate.clone());
                    report
                        .events
                        .push((candidate.clone(), RefreshEventKind::Missing));
                    report.has_errors = true;
                }
                continue;
            }
        };

        // Entry type: regular (0o100000) vs symlink (0o120000) — a change is
        // always a needs-update, independent of `core.fileMode` (FM-03).
        let disk_type = if metadata.file_type().is_symlink() {
            0o120000
        } else {
            0o100000
        };
        if disk_type != mode & 0o170000 {
            if assume_valid {
                crate::utils::index_ext::clear_assume_valid(index, name, 0);
            }
            if !options.quiet {
                report.needs_update.push(candidate.clone());
                report
                    .events
                    .push((candidate.clone(), RefreshEventKind::NeedsUpdate));
                report.has_errors = true;
            }
            continue;
        }
        // Executable bit (regular files only; trust mode mirrors core.fileMode).
        if options.file_mode && disk_type == 0o100000 {
            let disk_exec = is_executable(&metadata);
            if disk_exec != (mode & 0o111 != 0) {
                if assume_valid {
                    crate::utils::index_ext::clear_assume_valid(index, name, 0);
                }
                if !options.quiet {
                    report.needs_update.push(candidate.clone());
                    report
                        .events
                        .push((candidate.clone(), RefreshEventKind::NeedsUpdate));
                    report.has_errors = true;
                }
                continue;
            }
        }

        // Stat comparison: ctime + mtime + size. A stat-equal entry is trusted
        // (git's racy-clean heuristic — content changed within the same
        // timestamp granularity is invisible to refresh, exactly as in git).
        if stat_matches(&metadata, index, name) {
            continue;
        }
        // Stat changed: re-hash with the REAL blob hash (LFS/symlink aware).
        // Only a matching hash refreshes the stat; a differing one reports
        // needs-update without touching the entry (clearing CE_VALID under
        // `--really-refresh`).
        match crate::command::calc_file_blob_hash(&absolute) {
            Ok(actual) if actual == hash => {
                // Refresh: keep mode/hash/flags (including assume_valid), take
                // the fresh stat fields.
                let mut refreshed = IndexEntry::new(&metadata, hash, name.to_string());
                refreshed.mode = mode;
                crate::utils::index_ext::update_preserving_flags(index, refreshed);
                report.refreshed.push(candidate.clone());
            }
            _ => {
                if assume_valid {
                    crate::utils::index_ext::clear_assume_valid(index, name, 0);
                }
                if !options.quiet {
                    report.needs_update.push(candidate.clone());
                    report
                        .events
                        .push((candidate.clone(), RefreshEventKind::NeedsUpdate));
                    report.has_errors = true;
                }
            }
        }
    }
    report
}

/// Whether the worktree stat matches the stage-0 entry's stat fields.
///
/// Compares ctime + mtime + size against the recorded fields. Entries built by
/// `new_from_blob` (cacheinfo / index-info) carry zeroed times, so they are
/// always considered stale until a refresh records real stat data — the
/// intended plumbing behavior.
fn stat_matches(metadata: &fs::Metadata, index: &Index, name: &str) -> bool {
    let Some(entry) = index.get(name, 0) else {
        return false;
    };
    // The index stores the low 32 bits of the size (git-internal truncates
    // like Git's `sd_size`), so compare the same truncated value Git does
    // (`sd_size != (unsigned int) st_size`); a full-width comparison would
    // make every clean file of 4 GiB or more look stat-dirty and be re-hashed
    // on each refresh (issues/479 FX-479-03 review R3-P1-1).
    if metadata.len() as u32 != entry.size {
        return false;
    }
    let (disk_ctime, disk_mtime) = stat_times(metadata);
    let entry_ctime = git_internal::internal::index::Time::from_system_time(disk_ctime);
    let entry_mtime = git_internal::internal::index::Time::from_system_time(disk_mtime);
    entry.ctime == entry_ctime && entry.mtime == entry_mtime && {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            entry.dev == metadata.dev() as u32
                && entry.ino == metadata.ino() as u32
                && entry.uid == metadata.uid()
                && entry.gid == metadata.gid()
        }
        #[cfg(not(unix))]
        {
            true
        }
    }
}

/// The (ctime, mtime) pair of a metadata handle, following git-internal's
/// `index_ctime`/`index_mtime` mapping on every platform.
fn stat_times(metadata: &fs::Metadata) -> (std::time::SystemTime, std::time::SystemTime) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ctime = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::new(
                metadata.ctime().max(0) as u64,
                metadata.ctime_nsec().max(0) as u32,
            );
        let mtime = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::new(
                metadata.mtime().max(0) as u64,
                metadata.mtime_nsec().max(0) as u32,
            );
        (ctime, mtime)
    }
    #[cfg(not(unix))]
    {
        let created = metadata
            .created()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let modified = metadata.modified().unwrap_or(created);
        (created, modified)
    }
}

/// Whether a worktree file carries the executable bit (Unix only; elsewhere
/// regular files are never executable).
fn is_executable(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Force the executable bit on a tracked stage-0 entry — the shared core of
/// `add --chmod` and `update-index --chmod`.
///
/// Returns `Err(message)` when the path has no stage-0 entry or the entry is
/// not a regular file (symlinks `120000` and gitlinks `160000` carry no
/// executable bit); callers choose how to surface that (`add` records a
/// rejection, `update-index` dies with `cannot chmod <flip> '<path>'`).
/// Returns `Ok(true)` when the mode flipped, `Ok(false)` when it already
/// matched (a no-op). The entry's blob, size and extended flags are kept; the
/// stat fields are zeroed so the next status content-compares this entry
/// (2026-08-06 R0-8 review).
pub fn chmod_entry(index: &mut Index, path: &str, target_mode: u32) -> Result<bool, String> {
    let Some(existing) = index.get(path, 0) else {
        return Err(format!("cannot chmod '{path}': not in the index"));
    };
    let (mode, hash, size) = (existing.mode, existing.hash, existing.size);
    if mode & 0o170000 != 0o100000 {
        return Err(format!(
            "cannot chmod '{path}': entry is not a regular file (mode {mode:o})"
        ));
    }
    if mode == target_mode {
        return Ok(false);
    }
    let mut updated = IndexEntry::new_from_blob(path.to_string(), hash, size);
    updated.mode = target_mode;
    crate::utils::index_ext::update_preserving_flags(index, updated);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use git_internal::internal::{
        index::{Index, IndexEntry, Time},
        object::blob::Blob,
    };

    use super::refresh_unchanged_tracked;

    /// Track `name` with `staged` as its blob while the worktree holds
    /// `worktree` and the entry keeps the worktree file's exact stat.
    fn racy_index(dir: &std::path::Path, name: &str, staged: &str, worktree: &str) -> Index {
        let file = dir.join(name);
        std::fs::write(&file, worktree).expect("write worktree file");
        let metadata = std::fs::symlink_metadata(&file).expect("stat");
        let mut index = Index::new();
        index.add(IndexEntry::new(
            &metadata,
            Blob::from_content(staged).id,
            name.to_string(),
        ));
        index
    }

    fn mtime(dir: &std::path::Path, name: &str) -> std::time::SystemTime {
        std::fs::symlink_metadata(dir.join(name))
            .and_then(|meta| meta.modified())
            .expect("mtime")
    }

    /// Git's `ce_smudge_racily_clean_entry`: a stat-matching entry that is not
    /// older than the index snapshot and whose content differs is smudged.
    #[test]
    #[serial_test::serial(env)]
    fn racy_entry_with_different_content_is_smudged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = racy_index(dir.path(), "racy.txt", "old\n", "new\n");
        let snapshot = mtime(dir.path(), "racy.txt") - Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], dir.path(), true, Some(snapshot));
        assert_eq!(outcome.smudged, vec![std::path::PathBuf::from("racy.txt")]);
        assert!(outcome.refreshed.is_empty());
        assert!(outcome.index_changed);
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        let entry = index.get("racy.txt", 0).expect("still tracked");
        assert!(entry.mtime == zero && entry.ctime == zero, "stat zeroed");
        assert_eq!(entry.hash, Blob::from_content("old\n").id, "blob untouched");
    }

    /// A racily clean entry whose content still matches stays as it is.
    #[test]
    #[serial_test::serial(env)]
    fn racy_entry_with_same_content_is_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = racy_index(dir.path(), "same.txt", "same\n", "same\n");
        let snapshot = mtime(dir.path(), "same.txt") - Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], dir.path(), true, Some(snapshot));
        assert!(outcome.smudged.is_empty() && !outcome.index_changed);
    }

    /// An entry strictly older than the index snapshot is trusted and never
    /// re-read, matching the `status` racily-clean guard.
    #[test]
    #[serial_test::serial(env)]
    fn entry_older_than_snapshot_is_trusted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = racy_index(dir.path(), "old.txt", "old\n", "new\n");
        let snapshot = mtime(dir.path(), "old.txt") + Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], dir.path(), true, Some(snapshot));
        assert!(outcome.smudged.is_empty() && !outcome.index_changed);
    }

    /// R2-P1-1: a racy candidate that cannot be read is smudged (content
    /// unknown) instead of failing or being trusted. The permission change
    /// happens before the entry records its stat, because `chmod` moves ctime.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn unreadable_racy_entry_is_smudged() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("locked.txt");
        std::fs::write(&file, "same\n").expect("write");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
            .expect("make unreadable");
        let readable = std::fs::read(&file).is_ok();
        let metadata = std::fs::symlink_metadata(&file).expect("stat");
        let mut index = Index::new();
        index.add(IndexEntry::new(
            &metadata,
            Blob::from_content("same\n").id,
            "locked.txt".to_string(),
        ));
        let snapshot = metadata.modified().expect("mtime") - Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], dir.path(), true, Some(snapshot));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("restore mode");
        if readable {
            // Running as root: permissions do not block the read.
            return;
        }
        assert_eq!(
            outcome.smudged,
            vec![std::path::PathBuf::from("locked.txt")]
        );
        assert!(outcome.index_changed);
    }

    /// R3-P1-1: a clean file of 4 GiB or more matches its entry's truncated
    /// size, so refresh trusts it instead of re-hashing the whole payload.
    #[test]
    #[serial_test::serial(env)]
    fn clean_oversized_file_matches_truncated_index_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("huge.bin");
        // Sparse on APFS/ext4: no real 5 GiB is written.
        std::fs::File::create(&file)
            .and_then(|handle| handle.set_len(5 << 30))
            .expect("sparse file");
        let metadata = std::fs::symlink_metadata(&file).expect("stat");
        let mut index = Index::new();
        index.add(IndexEntry::new(
            &metadata,
            Blob::from_content("placeholder").id,
            "huge.bin".to_string(),
        ));
        assert!(super::stat_matches(&metadata, &index, "huge.bin"));
        // Trusted against a later snapshot: nothing is hashed or rewritten.
        let snapshot = metadata.modified().expect("mtime") + Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], dir.path(), true, Some(snapshot));
        assert!(outcome.refreshed.is_empty() && !outcome.index_changed);
    }

    /// R2-P1-1: an unreadable racily clean LFS-tracked file reaches the
    /// LFS branch of `calc_file_blob_hash`, which must return the read error
    /// (the panicking `generate_pointer_file` would abort here) so the entry
    /// is smudged as content-unknown.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn unreadable_racy_lfs_entry_is_smudged_without_panic() {
        use std::os::unix::fs::PermissionsExt;

        use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

        // SAFETY: `geteuid` only reads the process credential and has no pointer argument.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped (permission bits do not constrain root)");
            return;
        }
        let repo = tempfile::tempdir().expect("tempdir");
        setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        // The canonical worktree root, as production callers pass it.
        let workdir = crate::utils::util::working_dir();
        std::fs::write(workdir.join(".gitattributes"), "*.bin filter=lfs\n").expect("attributes");
        let file = workdir.join("big.bin");
        std::fs::write(&file, "payload\n").expect("write");
        assert!(
            crate::utils::lfs::is_lfs_tracked(&file),
            "fixture must take the LFS branch"
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
            .expect("make unreadable");
        let metadata = std::fs::symlink_metadata(&file).expect("stat");
        let hash_result = crate::command::calc_file_blob_hash(&file);
        let mut index = Index::new();
        index.add(IndexEntry::new(
            &metadata,
            Blob::from_content("payload\n").id,
            "big.bin".to_string(),
        ));
        let snapshot = metadata.modified().expect("mtime") - Duration::from_secs(2);
        let outcome =
            refresh_unchanged_tracked(&mut index, None, &[], &workdir, true, Some(snapshot));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644))
            .expect("restore mode");
        assert!(hash_result.is_err(), "the LFS read failure is an Err");
        assert_eq!(outcome.smudged, vec![std::path::PathBuf::from("big.bin")]);
    }

    #[test]
    fn beneath_refresh_updates_regular_file_and_smudges_racy_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("clean.txt"), "hello\n").expect("write clean");
        std::fs::write(dir.path().join("racy.txt"), "edited\n").expect("write racy");
        let racy_meta = std::fs::symlink_metadata(dir.path().join("racy.txt")).expect("racy stat");

        let mut index = Index::new();
        // `clean.txt` has zeroed stat (as rebuilt from a tree) and matching content.
        index.add(IndexEntry::new_from_blob(
            "clean.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));
        // `racy.txt` matches worktree stat but has different staged content and
        // is not strictly older than `snapshot`.
        index.add(IndexEntry::new(
            &racy_meta,
            Blob::from_content("staged\n").id,
            "racy.txt".to_string(),
        ));
        let snapshot = racy_meta.modified().expect("mtime") - Duration::from_secs(2);

        let outcome =
            super::refresh_unchanged_tracked_beneath(&mut index, dir.path(), true, Some(snapshot))
                .expect("beneath refresh succeeds");
        assert_eq!(
            outcome.refreshed,
            vec![std::path::PathBuf::from("clean.txt")]
        );
        assert_eq!(outcome.smudged, vec![std::path::PathBuf::from("racy.txt")]);
        assert!(outcome.index_changed);

        let clean_entry = index.get("clean.txt", 0).expect("clean entry");
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        assert!(clean_entry.mtime != zero, "clean stat refreshed");
        let racy_entry = index.get("racy.txt", 0).expect("racy entry");
        assert!(
            racy_entry.mtime == zero && racy_entry.ctime == zero,
            "racy stat zeroed"
        );
    }

    #[test]
    fn beneath_refresh_skips_missing_type_changes_and_handles_symlink_and_gitlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join("dir_replaced")).expect("mkdir");
        std::fs::create_dir(dir.path().join("submod")).expect("mkdir submod");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("target.txt", dir.path().join("sym_ok"))
                .expect("create tracked symlink");
            std::os::unix::fs::symlink("elsewhere", dir.path().join("file_now_sym"))
                .expect("create replacement symlink");
        }

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "missing.txt".to_string(),
            Blob::from_content("gone\n").id,
            5,
        ));
        index.add(IndexEntry::new_from_blob(
            "dir_replaced".to_string(),
            Blob::from_content("was-file\n").id,
            9,
        ));
        let mut gitlink =
            IndexEntry::new_from_blob("submod".to_string(), Blob::from_content("commit").id, 0);
        gitlink.mode = 0o160000;
        index.add(gitlink);
        #[cfg(unix)]
        {
            index.add(IndexEntry::new_from_blob(
                "file_now_sym".to_string(),
                Blob::from_content("was-file\n").id,
                9,
            ));
            let mut sym = IndexEntry::new_from_blob(
                "sym_ok".to_string(),
                Blob::from_content_bytes(b"target.txt".to_vec()).id,
                10,
            );
            sym.mode = 0o120000;
            index.add(sym);
        }

        let outcome = super::refresh_unchanged_tracked_beneath(&mut index, dir.path(), true, None)
            .expect("missing, typechange, gitlink, and symlink must not fail");
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        assert_eq!(index.get("missing.txt", 0).expect("missing").mtime, zero);
        assert_eq!(index.get("dir_replaced", 0).expect("dir").mtime, zero);
        assert_eq!(index.get("submod", 0).expect("gitlink").mtime, zero);
        #[cfg(unix)]
        {
            assert_eq!(
                index.get("file_now_sym", 0).expect("file_now_sym").mtime,
                zero
            );
            assert_eq!(outcome.refreshed, vec![std::path::PathBuf::from("sym_ok")]);
            assert_ne!(index.get("sym_ok", 0).expect("sym_ok").mtime, zero);
        }
        #[cfg(not(unix))]
        let _ = outcome;
    }

    #[cfg(unix)]
    #[test]
    fn beneath_refresh_fails_closed_on_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid` only reads the process credential and has no pointer argument.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, "topsecret\n").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "secret.txt".to_string(),
            Blob::from_content("topsecret\n").id,
            10,
        ));
        let err = super::refresh_unchanged_tracked_beneath(&mut index, dir.path(), true, None)
            .expect_err("unreadable regular file must fail closed");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("restore mode");
        assert!(err.contains("failed to open secret.txt"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn pinned_descriptor_hash_ignores_concurrent_leaf_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rel = std::path::Path::new("target.txt");
        let full = dir.path().join(rel);
        std::fs::write(&full, "original-bytes\n").expect("write original");

        let root = crate::utils::beneath::open_root(dir.path()).expect("open root");
        let mut handle = crate::utils::beneath::open_file_beneath_nonblocking(&root, rel)
            .expect("open pinned leaf");

        // Replace the pathname with an escaping symlink / different file AFTER
        // opening the descriptor; hashing the pinned descriptor must still see
        // the original inode's bytes and never follow the replacement.
        std::fs::remove_file(&full).expect("unlink original");
        std::fs::write(&full, "attacker-replacement\n").expect("write replacement");

        let actual = crate::command::calc_regular_file_blob_hash_from_file(
            &mut handle,
            dir.path(),
            &root,
            rel,
        )
        .expect("hash pinned descriptor");
        assert_eq!(actual, Some(Blob::from_content("original-bytes\n").id));
    }

    /// I660-11 AC1: when an ancestor directory component has been replaced by a
    /// symlink pointing outside the worktree, `try_refresh_unchanged_tracked`
    /// skips refreshing the entry without following the symlink.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_skips_symlinked_parent_without_following() {
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        std::fs::write(outside.path().join("secret.txt"), "hello\n").expect("write outside");
        std::os::unix::fs::symlink(outside.path(), workdir.path().join("sub"))
            .expect("symlink parent");

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "sub/secret.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));

        let outcome = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            workdir.path(),
            true,
            None,
            false,
        )
        .expect("symlinked parent must be skipped without error");
        assert!(
            outcome.refreshed.is_empty(),
            "must not refresh through symlinked parent: {:?}",
            outcome.refreshed
        );
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        let entry = index.get("sub/secret.txt", 0).expect("entry retained");
        assert_eq!(entry.mtime, zero, "stat must remain zeroed");
        assert_eq!(entry.ctime, zero, "ctime must remain zeroed");
    }

    /// I660-11 AC2: when the index entry has mode `120000`, refresh uses
    /// `fstatat(AT_SYMLINK_NOFOLLOW)` and `readlinkat` to record the symlink's
    /// full platform stat without following the target (verified with a dangling
    /// symlink target).
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_expected_symlink_uses_fstatat_nofollow() {
        use std::os::unix::fs::MetadataExt;

        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let link_path = workdir.path().join("link");
        let target = "does-not-exist-target.txt";
        std::os::unix::fs::symlink(target, &link_path).expect("create dangling symlink");

        let mut index = Index::new();
        let mut sym = IndexEntry::new_from_blob(
            "link".to_string(),
            Blob::from_content_bytes(target.as_bytes().to_vec()).id,
            target.len() as u32,
        );
        sym.mode = 0o120000;
        index.add(sym);

        let outcome = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            workdir.path(),
            true,
            None,
            false,
        )
        .expect("refreshing unchanged symlink must succeed");
        assert_eq!(outcome.refreshed, vec![std::path::PathBuf::from("link")]);
        assert!(outcome.index_changed);

        let meta = std::fs::symlink_metadata(&link_path).expect("lstat symlink");
        let (expected_ctime, expected_mtime) = super::stat_times(&meta);
        let entry = index.get("link", 0).expect("symlink entry");
        assert_eq!(entry.mode, 0o120000);
        assert_eq!(entry.ctime, Time::from_system_time(expected_ctime));
        assert_eq!(entry.mtime, Time::from_system_time(expected_mtime));
        assert_eq!(entry.dev, meta.dev() as u32);
        assert_eq!(entry.ino, meta.ino() as u32);
        assert_eq!(entry.uid, meta.uid());
        assert_eq!(entry.gid, meta.gid());
        assert_eq!(entry.size, meta.len() as u32);
    }

    /// I660-11 AC3: when a regular-file (`100644`) index entry's final component
    /// has been replaced by a symlink pointing to a file with identical bytes,
    /// `openat(O_NOFOLLOW)` refuses to follow the symlink and leaves the entry
    /// unrefreshed.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_rejects_unexpected_final_symlink() {
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "matched\n").expect("write outside file");
        std::os::unix::fs::symlink(&outside_file, workdir.path().join("plain.txt"))
            .expect("replace regular file with symlink");

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "plain.txt".to_string(),
            Blob::from_content("matched\n").id,
            8,
        ));

        let outcome = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            workdir.path(),
            true,
            None,
            false,
        )
        .expect("type change to symlink must not follow and must not abort refresh");
        assert!(
            outcome.refreshed.is_empty(),
            "must not refresh regular entry replaced by symlink: {:?}",
            outcome.refreshed
        );
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        let entry = index.get("plain.txt", 0).expect("plain entry");
        assert_eq!(entry.mtime, zero, "stat must remain zeroed");
        assert_eq!(entry.ctime, zero, "ctime must remain zeroed");
    }

    /// I660-11 AC8: on non-Unix platforms lacking `O_NOFOLLOW` descriptor
    /// traversal, any symlink path component (ancestor or final) fails closed
    /// with `Err` and never follows or refreshes the entry.
    #[cfg(not(unix))]
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_non_unix_symlink_component_returns_err() {
        let workdir = tempfile::tempdir().expect("workdir tempdir");
        let outside = tempfile::tempdir().expect("outside tempdir");
        let outside_file = outside.path().join("secret.txt");
        std::fs::write(&outside_file, "hello\n").expect("write outside");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&outside_file, workdir.path().join("link.txt"))
                .is_err()
            {
                return;
            }
        }
        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "link.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));
        let err = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            workdir.path(),
            true,
            None,
            false,
        )
        .expect_err("non-Unix symlink component must return Err");
        assert!(err.to_string().contains("symlink"), "{err}");
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        let entry = index.get("link.txt", 0).expect("entry preserved");
        assert_eq!(entry.mtime, zero, "stat must remain zeroed");
    }

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            // SAFETY: caller tests hold #[serial_test::serial(env)].
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: caller tests hold #[serial_test::serial(env)].
            unsafe {
                if let Some(prev) = self.previous.take() {
                    std::env::set_var(self.key, prev);
                } else {
                    std::env::remove_var(self.key);
                }
            }
        }
    }

    /// I660-02 AC1: `try_refresh_unchanged_tracked` skips `NotFound` entries
    /// (compatible with `ignore_missing = true`) while refreshing existing
    /// unchanged entries without returning `Err`.
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_skips_not_found_when_ignore_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("present.txt"), "hello\n").expect("write present");

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "gone.txt".to_string(),
            Blob::from_content("missing\n").id,
            8,
        ));
        index.add(IndexEntry::new_from_blob(
            "present.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));

        let outcome = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            dir.path(),
            true,
            None,
            false,
        )
        .expect("missing entry must be skipped without Err");
        assert_eq!(
            outcome.refreshed,
            vec![std::path::PathBuf::from("present.txt")]
        );
        assert!(outcome.index_changed);
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        assert_eq!(index.get("gone.txt", 0).expect("gone entry").mtime, zero);
        assert_ne!(
            index.get("present.txt", 0).expect("present entry").mtime,
            zero
        );
    }

    /// I660-02 AC2: `try_refresh_unchanged_tracked` fails closed with `Err` on
    /// non-`NotFound` stat errors (both injected `stat` and real Unix
    /// permission errors).
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_fails_on_stat_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), "hello\n").expect("write a");
        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));

        {
            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
            let err = super::try_refresh_unchanged_tracked(
                &mut index,
                None,
                &[],
                dir.path(),
                true,
                None,
                false,
            )
            .expect_err("injected stat failure must return Err");
            assert!(
                err.to_string()
                    .contains("injected stat refresh failure (stat)"),
                "unexpected error: {err}"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // SAFETY: `geteuid` only reads the process credential and has no pointer argument.
            if unsafe { libc::geteuid() } != 0 {
                let locked = dir.path().join("locked_dir");
                std::fs::create_dir(&locked).expect("mkdir locked_dir");
                std::fs::write(locked.join("b.txt"), "hello\n").expect("write b");
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
                    .expect("chmod 000 dir");
                let mut locked_index = Index::new();
                locked_index.add(IndexEntry::new_from_blob(
                    "locked_dir/b.txt".to_string(),
                    Blob::from_content("hello\n").id,
                    6,
                ));
                let result = super::try_refresh_unchanged_tracked(
                    &mut locked_index,
                    None,
                    &[],
                    dir.path(),
                    true,
                    None,
                    false,
                );
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755))
                    .expect("restore dir perms");
                let err = result.expect_err("unreadable parent dir must fail closed");
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
            }
        }
    }

    /// I660-02 AC3: `try_refresh_unchanged_tracked` fails closed with `Err` on
    /// content-hash read errors on the opened descriptor (`content` injection).
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_fails_on_content_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("dirty.txt"), "hello\n").expect("write dirty");
        let mut index = Index::new();
        // Zeroed stat forces the content-hash branch on the opened fd.
        index.add(IndexEntry::new_from_blob(
            "dirty.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "content");
        let err = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            dir.path(),
            true,
            None,
            false,
        )
        .expect_err("injected content failure must return Err");
        assert!(
            err.to_string()
                .contains("injected stat refresh failure (content)"),
            "unexpected error: {err}"
        );
    }

    /// I660-02 AC4: `try_refresh_unchanged_tracked` fails closed with `Err` on
    /// racy-clean recheck errors (`racy` injection).
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_fails_on_racy_recheck_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut index = racy_index(dir.path(), "racy.txt", "same\n", "same\n");
        let snapshot = mtime(dir.path(), "racy.txt") - Duration::from_secs(2);

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "racy");
        let err = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            dir.path(),
            true,
            Some(snapshot),
            false,
        )
        .expect_err("injected racy recheck failure must return Err");
        assert!(
            err.to_string()
                .contains("injected stat refresh failure (racy)"),
            "unexpected error: {err}"
        );
    }

    /// I660-02 AC5: `try_refresh_unchanged_tracked` with
    /// `preserve_assume_valid = true` keeps `assume_valid` (`CE_VALID`) entries
    /// untouched while still refreshing ordinary tracked entries.
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_preserves_assume_valid() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("assumed.txt"), "hello\n").expect("write assumed");
        std::fs::write(dir.path().join("normal.txt"), "world\n").expect("write normal");

        let mut index = Index::new();
        let mut assumed = IndexEntry::new_from_blob(
            "assumed.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        );
        assumed.flags.assume_valid = true;
        index.add(assumed);
        index.add(IndexEntry::new_from_blob(
            "normal.txt".to_string(),
            Blob::from_content("world\n").id,
            6,
        ));

        let outcome = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            dir.path(),
            true,
            None,
            true,
        )
        .expect("refresh must succeed");
        assert_eq!(
            outcome.refreshed,
            vec![std::path::PathBuf::from("normal.txt")]
        );
        let assumed_entry = index.get("assumed.txt", 0).expect("assumed entry");
        assert!(
            assumed_entry.flags.assume_valid,
            "assume_valid (CE_VALID) must be preserved when preserve_assume_valid=true"
        );
        let zero = Time::from_system_time(std::time::UNIX_EPOCH);
        assert_eq!(
            assumed_entry.mtime, zero,
            "assume_valid entry must be skipped untouched"
        );
        assert_ne!(
            index.get("normal.txt", 0).expect("normal entry").mtime,
            zero
        );
    }

    /// I660-02 AC6: `refresh_unchanged_tracked` delegates directly to
    /// `try_refresh_unchanged_tracked` rather than maintaining a separate
    /// refresh implementation.
    #[test]
    #[serial_test::serial(env)]
    fn refresh_unchanged_tracked_delegates_to_try_refresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("clean.txt"), "hello\n").expect("write clean");

        // When the `try_refresh_unchanged_tracked` failpoint fires, the
        // wrapper observes its `Err` and does not run a fallback refresh pass.
        let mut fail_index = Index::new();
        fail_index.add(IndexEntry::new_from_blob(
            "clean.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));
        {
            let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
            let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
            let outcome =
                refresh_unchanged_tracked(&mut fail_index, None, &[], dir.path(), true, None);
            assert!(
                outcome.refreshed.is_empty() && !outcome.index_changed,
                "refresh_unchanged_tracked must delegate to try_refresh_unchanged_tracked"
            );
            let zero = Time::from_system_time(std::time::UNIX_EPOCH);
            assert_eq!(
                fail_index.get("clean.txt", 0).expect("entry").mtime,
                zero,
                "delegated failpoint must prevent stat refresh"
            );
        }

        // Without failpoint, delegation refreshes unchanged entries and
        // inherits no-follow symlinked-parent protection on Unix.
        let mut ok_index = Index::new();
        ok_index.add(IndexEntry::new_from_blob(
            "clean.txt".to_string(),
            Blob::from_content("hello\n").id,
            6,
        ));
        #[cfg(unix)]
        let _outside = {
            let outside = tempfile::tempdir().expect("outside tempdir");
            std::fs::write(outside.path().join("secret.txt"), "hello\n").expect("write outside");
            std::os::unix::fs::symlink(outside.path(), dir.path().join("sub"))
                .expect("symlink parent");
            ok_index.add(IndexEntry::new_from_blob(
                "sub/secret.txt".to_string(),
                Blob::from_content("hello\n").id,
                6,
            ));
            outside
        };
        let outcome = refresh_unchanged_tracked(&mut ok_index, None, &[], dir.path(), true, None);
        assert_eq!(
            outcome.refreshed,
            vec![std::path::PathBuf::from("clean.txt")]
        );
        assert!(outcome.index_changed);
        #[cfg(unix)]
        {
            let zero = Time::from_system_time(std::time::UNIX_EPOCH);
            assert_eq!(
                ok_index.get("sub/secret.txt", 0).expect("sub entry").mtime,
                zero,
                "delegation must not follow symlinked parent"
            );
        }
    }

    /// I660-02 AC7: a stat error in `try_refresh_unchanged_tracked` must not
    /// overwrite the entry's existing stat fields with zeros.
    #[test]
    #[serial_test::serial(env)]
    fn try_refresh_stat_error_does_not_write_zero() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("keep.txt"), "hello\n").expect("write keep");

        let mut index = Index::new();
        let mut entry =
            IndexEntry::new_from_blob("keep.txt".to_string(), Blob::from_content("hello\n").id, 6);
        let original_ctime =
            Time::from_system_time(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_001));
        let original_mtime =
            Time::from_system_time(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_002));
        entry.ctime = original_ctime.clone();
        entry.mtime = original_mtime.clone();
        entry.dev = 7;
        entry.ino = 42;
        entry.uid = 1000;
        entry.gid = 1000;
        index.add(entry);

        let _env_test = ScopedEnvVar::set("LIBRA_TEST", "1");
        let _env_fail = ScopedEnvVar::set("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat");
        let err = super::try_refresh_unchanged_tracked(
            &mut index,
            None,
            &[],
            dir.path(),
            true,
            None,
            false,
        )
        .expect_err("stat error must fail closed");
        assert!(
            err.to_string()
                .contains("injected stat refresh failure (stat)"),
            "unexpected error: {err}"
        );

        let after = index.get("keep.txt", 0).expect("entry retained");
        assert_eq!(after.ctime, original_ctime, "ctime must not be zeroed");
        assert_eq!(after.mtime, original_mtime, "mtime must not be zeroed");
        assert_eq!(after.dev, 7, "dev must not be zeroed");
        assert_eq!(after.ino, 42, "ino must not be zeroed");
        assert_eq!(after.size, 6, "size must not be zeroed");
    }
}
