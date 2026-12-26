//! Repo-root fd / no-follow / beneath directory traversal (plan-20260715 WIO-02).
//!
//! Status probe and worktree scans must not follow a directory that is
//! swapped for an escaping symlink between `symlink_metadata` and `read_dir`.
//! Every listing, marker probe, and lstat is derived from a repo-root
//! directory fd/handle:
//!
//! - Linux: `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`
//! - other Unix: component-wise `openat(O_NOFOLLOW | O_DIRECTORY)`
//! - Windows: `FILE_FLAG_OPEN_REPARSE_POINT` + fail closed on a reparse point
//!
//! A path that escapes the root, or any symlink component during directory
//! descent, is returned as an I/O error (mapped to `IoBlocked` by callers).
//! There is no fallback to a naked path open after a beneath failure.

#[cfg(not(windows))]
use std::cell::RefCell;
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

mod entry_identity;
pub use entry_identity::{
    EntryIdentity, EntryIdentityKey, EntryKind, entry_identity_beneath, identity_for_file,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct RootIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume: u32,
    #[cfg(windows)]
    index: u64,
}

#[cfg(not(windows))]
thread_local! {
    static CACHED_ROOT: RefCell<Option<(PathBuf, RootIdentity, fs::File)>> =
        const { RefCell::new(None) };
}

#[cfg(windows)]
type CachedRootSlot = std::sync::Mutex<Option<(PathBuf, RootIdentity, fs::File)>>;

#[cfg(windows)]
static ALL_CACHED_ROOTS: std::sync::LazyLock<
    std::sync::Mutex<Vec<std::sync::Weak<CachedRootSlot>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

#[cfg(windows)]
thread_local! {
    static CACHED_ROOT: std::sync::Arc<CachedRootSlot> = register_cached_root_slot();
}

#[cfg(windows)]
fn register_cached_root_slot() -> std::sync::Arc<CachedRootSlot> {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    {
        let mut roots = ALL_CACHED_ROOTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        roots.retain(|weak| weak.strong_count() > 0);
        roots.push(std::sync::Arc::downgrade(&slot));
    }
    slot
}

/// Release the thread-local root pin.
///
/// On Windows this clears every live thread's cached root pin. Destructive
/// callers must invoke this after dropping their own root handle and
/// immediately before unlinking the root: on Windows an open_root pin
/// intentionally omits FILE_SHARE_DELETE, so the cached handle otherwise
/// turns a valid worktree removal into os error 32.
#[doc(hidden)]
pub fn clear_cached_root() {
    #[cfg(not(windows))]
    CACHED_ROOT.with(|slot| {
        slot.borrow_mut().take();
    });

    #[cfg(windows)]
    {
        let slots: Vec<std::sync::Arc<CachedRootSlot>> = {
            let mut roots = ALL_CACHED_ROOTS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut slots = Vec::with_capacity(roots.len());
            roots.retain(|weak| {
                if let Some(slot) = weak.upgrade() {
                    slots.push(slot);
                    true
                } else {
                    false
                }
            });
            drop(roots);
            slots
        };
        for slot in slots {
            slot.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
    }
}

/// Open the repository working tree as a directory fd/handle.
///
/// The beneath boundary is the root directory itself, so `root`'s own final
/// component is pinned no-follow: a symlinked root is rejected. Components
/// *above* the root are outside the boundary and resolve normally — they are
/// routinely symlinks on real systems (macOS ships `/var -> private/var` and
/// `/tmp -> private/tmp`, so every `TMPDIR` path crosses one), and the callers
/// hand in a path that ordinary repository discovery already resolved.
/// Requiring them to be symlink-free would fail closed on legitimate trees
/// without adding a guarantee: once the root fd is held, descent never
/// re-traverses an ancestor, and `root_cache_still_valid` re-pins the
/// directory identity (which `symlink_metadata` also resolves through
/// ancestors) before any cached fd is reused.
///
/// The opened descriptor is cached per thread for the current root path, but
/// only reused when the path still names the same directory identity (so a
/// rename+recreate at the same pathname cannot keep status on a stale tree).
pub fn open_root(root: &Path) -> io::Result<fs::File> {
    let abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir()?.join(root)
    };
    let abs = lexical_normalize(&abs);
    // A cached descriptor into a live FUSE workspace pins the mount, making
    // `worktree remove` fail with EBUSY even after callers drop their handles.
    // Keep these roots transient; the common metadata root is still cached.
    #[cfg(unix)]
    if inside_managed_fuse_workspace(&abs) {
        return open_root_uncached(&abs);
    }
    CACHED_ROOT.with(|slot| {
        #[cfg(not(windows))]
        let mut slot = slot.borrow_mut();
        #[cfg(windows)]
        let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached, identity, file)) = slot.as_ref()
            && cached == &abs
            && root_cache_still_valid(file, identity, &abs)
        {
            return dup_file(file);
        }
        let opened = open_root_uncached(&abs)?;
        let identity = file_identity(&opened)?;
        let dup = dup_file(&opened)?;
        *slot = Some((abs, identity, opened));
        Ok(dup)
    })
}

#[cfg(unix)]
fn inside_managed_fuse_workspace(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor.file_name().is_some_and(|name| name == "workspace")
            && ancestor
                .parent()
                .and_then(Path::parent)
                .is_some_and(|fuse| fuse.file_name().is_some_and(|name| name == "fuse"))
            && ancestor
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .is_some_and(|worktree| worktree.file_name().is_some_and(|name| name == "worktree"))
            && ancestor
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::parent)
                .is_some_and(|common| common.file_name().is_some_and(|name| name == ".libra"))
    })
}

fn root_cache_still_valid(file: &fs::File, cached: &RootIdentity, path: &Path) -> bool {
    let Ok(fd_id) = file_identity(file) else {
        return false;
    };
    if &fd_id != cached {
        return false;
    }
    let Ok(path_id) = path_identity_nofollow(path) else {
        return false;
    };
    &path_id == cached
}

#[cfg(unix)]
fn file_identity(file: &fs::File) -> io::Result<RootIdentity> {
    identity_from_metadata(&file.metadata()?)
}

#[cfg(windows)]
fn file_identity(file: &fs::File) -> io::Result<RootIdentity> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok(RootIdentity {
        volume: info.dwVolumeSerialNumber,
        index,
    })
}

#[cfg(unix)]
fn path_identity_nofollow(path: &Path) -> io::Result<RootIdentity> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::other("beneath root is a symlink"));
    }
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "status beneath root is not a directory",
        ));
    }
    identity_from_metadata(&meta)
}

#[cfg(windows)]
fn path_identity_nofollow(path: &Path) -> io::Result<RootIdentity> {
    let path = crate::utils::path_ntfs::to_extended_length_path_if_needed(path);
    let file = open_windows_dir_nofollow(&path)?;
    file_identity(&file)
}

#[cfg(unix)]
fn identity_from_metadata(meta: &fs::Metadata) -> io::Result<RootIdentity> {
    use std::os::unix::fs::MetadataExt;
    Ok(RootIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

fn open_root_uncached(abs: &Path) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let rel = abs.strip_prefix("/").unwrap_or(abs);
        if is_root_rel(rel) {
            return fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
                .open("/");
        }
        // Resolve the root's ancestors normally (see `open_root`: they sit
        // above the beneath boundary and are symlinks on stock macOS), then
        // pin the root component itself through `openat(O_NOFOLLOW)` so a
        // symlinked root is still rejected.
        let (parent, name) = match (abs.parent(), abs.file_name()) {
            (Some(parent), Some(name)) => (parent, name),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath root must be an absolute path with a final component",
                ));
            }
        };
        let parent_dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(parent)?;
        open_beneath_openat_walk(&parent_dir, Path::new(name))
    }
    #[cfg(windows)]
    {
        // Same contract as the Unix arm: `FILE_FLAG_OPEN_REPARSE_POINT`
        // applies to the final component, so a reparse-point root fails
        // closed while junctions above the root resolve normally.
        let extended = crate::utils::path_ntfs::to_extended_length_path_if_needed(abs);
        open_windows_dir_nofollow(&extended)
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

/// Typed error payload carried inside `io::Error::other(...)` when a beneath
/// open rejects a reparse point / symlink or an escaped path.
#[derive(Debug)]
struct BeneathReparseOrEscapeError(&'static str);

impl std::fmt::Display for BeneathReparseOrEscapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for BeneathReparseOrEscapeError {}

/// Return `true` only when `err` is an explicit reparse-point / symlink /
/// escape rejection synthesized by `beneath` (never matching arbitrary
/// `io::ErrorKind::Other` I/O failures).
pub fn is_beneath_reparse_or_escape_error(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<BeneathReparseOrEscapeError>())
}

/// Open `rel` beneath `root` without following any symlink component.
///
/// `rel` is worktree-relative. Empty / `.` returns a duplicate of `root`.
/// Absolute `rel` is rejected. Escape or symlink-in-descent is an error.
pub fn open_beneath(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    if rel.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path must be worktree-relative",
        ));
    }
    if is_root_rel(rel) {
        return dup_file(root);
    }
    reject_dotdot(rel)?;
    if test_force_beneath_escape(rel) {
        return Err(io::Error::other(BeneathReparseOrEscapeError(
            "beneath open escaped the repository root",
        )));
    }
    open_beneath_platform(root, rel)
}

/// Whether `left` and `right` are the same directory entry, without following
/// a symlink at either path. Ancestor symlinks are not followed: the walk uses
/// the no-follow beneath open.
pub fn same_nofollow_entry(root: &fs::File, left: &Path, right: &Path) -> io::Result<bool> {
    let left = nofollow_identity(root, left)?;
    let right = nofollow_identity(root, right)?;
    Ok(left == right)
}

/// `lstat` of `rel` beneath `root` (final component may be a symlink leaf).
pub fn lstat_beneath(root: &fs::File, rel: &Path) -> io::Result<RawLstat> {
    if rel.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path must be worktree-relative",
        ));
    }
    if is_root_rel(rel) {
        return RawLstat::from_metadata(&root.metadata()?);
    }
    reject_dotdot(rel)?;
    lstat_beneath_platform(root, rel)
}

/// Open a regular file beneath an already-pinned root without following any
/// symlink. The returned descriptor, rather than the pathname, is the source
/// for all subsequent reads so a rename/replacement cannot redirect them.
pub fn open_file_beneath(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    open_file_beneath_with_nonblocking(root, rel, false)
}

/// Open a regular file without blocking on a special-file replacement.
pub fn open_file_beneath_nonblocking(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    open_file_beneath_with_nonblocking(root, rel, true)
}

fn open_file_beneath_with_nonblocking(
    root: &fs::File,
    rel: &Path,
    nonblocking: bool,
) -> io::Result<fs::File> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    open_file_in_dir(&directory, name, root, nonblocking)
}

/// Open a regular file beneath an already-pinned root without following
/// symlinks or blocking on special files (e.g. FIFOs), returning a descriptor
/// ready for ordinary blocking reads.
///
/// Opens with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, immediately `fstat`s the
/// descriptor to verify it is a regular file (rejecting FIFOs, sockets,
/// devices, directories, and symlinks before any read), and clears `O_NONBLOCK`
/// before returning the descriptor.
pub fn open_file_beneath_blocking(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    let file = open_file_beneath_nonblocking(root, rel)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is a valid, verified regular-file descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(file)
}

/// Read a regular file beneath an already-pinned root without following
/// symlinks or blocking on special files (e.g. FIFOs).
pub fn read_file_beneath(root: &fs::File, rel: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_file_beneath_blocking(root, rel)?;
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(bytes)
}

/// Read at most `max_bytes` from a regular file beneath an already-pinned root
/// without following symlinks or blocking on special files.
///
/// Checks `fstat` size BEFORE allocating or reading any bytes, then bounds the
/// read with `Take(max_bytes + 1)` so concurrent file growth also fails closed
/// without unbounded allocation.
pub fn read_file_beneath_bounded(
    root: &fs::File,
    rel: &Path,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let file = open_file_beneath_blocking(root, rel)?;
    let declared_len = file.metadata()?.len();
    if declared_len > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file size {declared_len} exceeds maximum allowed {max_bytes} bytes"),
        ));
    }
    let cap = usize::try_from(declared_len)
        .unwrap_or(0)
        .min(max_bytes)
        .min(1024 * 1024);
    let mut bytes = Vec::with_capacity(cap);
    let limit = (max_bytes as u64).saturating_add(1);
    io::Read::read_to_end(&mut io::Read::take(file, limit), &mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file size exceeds maximum allowed {max_bytes} bytes"),
        ));
    }
    Ok(bytes)
}

/// Replace a regular file beneath an already-pinned root without following a
/// symlink at any path component.
///
/// The parent directory is held by descriptor while the leaf is opened. The
/// leaf is verified to be regular before it is truncated, so a concurrent
/// replacement cannot redirect the write through a symlink or special file.
/// When `create` is true, a missing regular leaf is created with owner-only
/// permissions on Unix.
pub fn write_regular_file_beneath(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    create: bool,
) -> io::Result<()> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    write_regular_file_beneath_platform(root, rel, bytes, create)
}

/// Remove a regular file beneath an already-pinned root without following a
/// symlink or reparse point at any path component.
///
/// On Unix, traversal uses `openat(O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` and
/// deletion uses `unlinkat` directly on the verified parent directory
/// descriptor. On Windows, the leaf handle is opened with
/// `FILE_FLAG_OPEN_REPARSE_POINT`, verified to be a non-reparse regular file
/// beneath `root` via `assert_handle_beneath`, and unlinked via
/// `SetFileInformationByHandle(FileDispositionInfoEx)` on that exact handle,
/// ignoring a read-only attribute without clearing it on hard-linked aliases
/// when the filesystem supports it.
pub fn remove_regular_file_beneath(root: &fs::File, rel: &Path) -> io::Result<()> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    remove_regular_file_beneath_platform(root, rel, false)
}

/// Remove a regular file or symlink beneath an already-pinned `root` without
/// following symlinks or reparse points along any ancestor (or the leaf itself).
///
/// Rejects non-symlink directories with [`io::ErrorKind::IsADirectory`].
pub fn remove_file_or_symlink_beneath(root: &fs::File, rel: &Path) -> io::Result<()> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    remove_regular_file_beneath_platform(root, rel, true)
}

/// Exclusively create a new regular file beneath an already-pinned `root` without
/// following symlinks or reparse points, invoking `on_created` immediately after
/// exclusive creation succeeds and **before** writing `bytes`.
///
/// Fails with [`io::ErrorKind::AlreadyExists`] if any entry already occupies `rel`.
pub fn create_new_regular_file_beneath<F>(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    on_created: F,
) -> io::Result<()>
where
    F: FnOnce() -> io::Result<()>,
{
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    create_new_regular_file_beneath_platform(root, rel, bytes, on_created)
}

/// Atomically verify and conditionally replace an existing regular file beneath
/// `root` only if its current contents equal `expected` bytes.
///
/// Returns `Ok(None)` when the file matched `expected` and was replaced (invoking
/// `on_will_replace` before mutating bytes), or `Ok(Some(actual_bytes))` when
/// the file's contents differed and were left untouched.
pub fn replace_regular_file_if_matches_beneath<F>(
    root: &fs::File,
    rel: &Path,
    expected: &[u8],
    replacement: &[u8],
    on_will_replace: F,
) -> io::Result<Option<Vec<u8>>>
where
    F: FnOnce() -> io::Result<()>,
{
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    replace_regular_file_if_matches_beneath_platform(
        root,
        rel,
        expected,
        replacement,
        on_will_replace,
    )
}

/// Remove an empty non-symlink / non-reparse directory beneath an already-pinned
/// `root` without following symlinks or junctions.
pub fn remove_empty_dir_beneath(root: &fs::File, rel: &Path) -> io::Result<()> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath directory path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    remove_empty_dir_beneath_platform(root, rel)
}

/// Create directory `rel` (and any missing parent directories) strictly beneath
/// an already-pinned `root` without following symlinks or reparse points at any
/// component.
///
/// On Unix, when `unix_mode` is `Some(mode)`, `mode & 0o7777` is passed
/// directly to `mkdirat` so directory creation and permission assignment happen
/// atomically in one kernel syscall (subject to the process umask) without a
/// post-create `fchmod` race. Existing directories are verified via no-follow
/// `open_beneath` and their permissions are never modified.
pub fn ensure_dir_beneath(root: &fs::File, rel: &Path, unix_mode: Option<u32>) -> io::Result<()> {
    let (parents, leaf) = split_beneath_components(rel)?;
    ensure_dir_beneath_platform(root, &parents, &leaf, unix_mode)
}

/// Atomically create or replace a regular file beneath an already-pinned `root`
/// without following symlinks or reparse points at any path component.
///
/// Missing parent directories are created strictly relative to `root`
/// (`mkdirat` + no-follow `open_beneath` on Unix; handle-relative NT syscalls
/// on Windows). Existing symlink or directory leaves fail closed. On Unix,
/// when `unix_mode` is `Some(mode)`, `fchmod` is applied directly to the staged
/// temporary file descriptor before `renameat` publishes it.
pub fn write_regular_file_atomic_beneath(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let (parents, leaf) = split_beneath_components(rel)?;
    write_regular_file_atomic_beneath_platform(root, &parents, &leaf, unix_mode, |file| {
        io::Write::write_all(file, bytes)
    })
}

/// Atomically create or replace a regular file beneath an already-pinned `root`
/// by streaming bytes from `reader`, without following symlinks or reparse
/// points at any path component.
///
/// Semantics match [`write_regular_file_atomic_beneath`], avoiding full-file
/// in-memory buffering when restoring or materializing large files from disk.
pub fn write_regular_file_atomic_beneath_from_reader(
    root: &fs::File,
    rel: &Path,
    reader: &mut dyn io::Read,
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let (parents, leaf) = split_beneath_components(rel)?;
    write_regular_file_atomic_beneath_platform(root, &parents, &leaf, unix_mode, |file| {
        io::copy(reader, file).map(|_| ())
    })
}

/// Atomically create or replace a symbolic link beneath an already-pinned
/// `root` without following symlinks or reparse points along any parent
/// component.
///
/// Missing parent directories are created strictly relative to `root`. An
/// existing directory at the leaf fails closed. On Windows the target bytes
/// are materialized as a regular file, matching Git's `core.symlinks=false`
/// checkout representation; other non-Unix platforms return
/// [`io::ErrorKind::Unsupported`].
pub fn create_symlink_beneath(root: &fs::File, rel: &Path, target: &[u8]) -> io::Result<()> {
    let (parents, leaf) = split_beneath_components(rel)?;
    create_symlink_beneath_platform(root, &parents, &leaf, target)
}

/// Update the Unix permission bits of an existing regular file beneath an
/// already-pinned `root` without following symlinks at any component.
///
/// Opens the target via [`open_file_beneath_nonblocking`] (`O_NOFOLLOW` +
/// regular-file check) and applies `fchmod` directly to the verified
/// descriptor on Unix. On non-Unix platforms this verifies the regular file
/// exists beneath `root` without following reparse points and returns `Ok(())`.
pub fn chmod_regular_file_beneath(root: &fs::File, rel: &Path, unix_mode: u32) -> io::Result<()> {
    let file = open_file_beneath_nonblocking(root, rel)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `file` is an open, verified regular-file descriptor beneath `root`.
        let rc = unsafe { libc::fchmod(file.as_raw_fd(), (unix_mode & 0o7777) as libc::mode_t) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (file, unix_mode);
        Ok(())
    }
}

fn split_beneath_components(
    rel: &Path,
) -> io::Result<(Vec<std::ffi::OsString>, std::ffi::OsString)> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    let mut components = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => components.push(name.to_os_string()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path must not contain '..' or a prefix",
                ));
            }
        }
    }
    let leaf = components.pop().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    Ok((components, leaf))
}

/// Read a symlink's target bytes relative to a pinned root and parent
/// descriptor. This never follows the symlink or reopens it by pathname.
pub fn read_symlink_beneath(root: &fs::File, rel: &Path) -> io::Result<Vec<u8>> {
    if rel.is_absolute() || is_root_rel(rel) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath symlink path must be a non-empty relative path",
        ));
    }
    reject_dotdot(rel)?;
    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath symlink path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    read_symlink_in_dir(&directory, name, root)
}

/// Read one symlink target and report the bytes every read attempt returned.
///
/// The caller uses this to charge a shared byte budget for the real work a
/// retried read performs.
pub fn read_symlink_beneath_counted(root: &fs::File, rel: &Path) -> (io::Result<Vec<u8>>, u64) {
    if rel.is_absolute() || is_root_rel(rel) {
        return (
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath symlink path must be a non-empty relative path",
            )),
            0,
        );
    }
    if let Err(error) = reject_dotdot(rel) {
        return (Err(error), 0);
    }
    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let Some(name) = rel.file_name() else {
        return (
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath symlink path has no final component",
            )),
            0,
        );
    };
    let directory = match parent {
        Some(parent) => open_beneath(root, parent),
        None => dup_file(root),
    };
    match directory {
        Ok(directory) => read_symlink_in_dir_counted(&directory, name, root),
        Err(error) => (Err(error), 0),
    }
}

fn open_file_in_dir(
    directory: &fs::File,
    name: &std::ffi::OsStr,
    root: &fs::File,
    nonblocking: bool,
) -> io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};

        let _ = root;
        let c_name = component_cstring(name)?;
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY
                    | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC
                    | if nonblocking { libc::O_NONBLOCK } else { 0 },
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath file path is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;

        let _ = nonblocking;
        let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
        let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
        let file = open_windows_nofollow(&directory_path.join(name), false, false, true)?;
        assert_handle_beneath(&file, &root_path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath file path is not a regular file",
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (directory, name, root, nonblocking);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "beneath file open unsupported on this platform",
        ))
    }
}

#[cfg(unix)]
fn write_regular_file_beneath_platform(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    create: bool,
) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path contains an interior NUL",
        )
    })?;
    let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let flags = if create { flags | libc::O_CREAT } else { flags };
    // SAFETY: `directory` and the NUL-terminated leaf name remain live for
    // the syscall. O_NOFOLLOW protects the final component while the parent
    // descriptor, opened through `open_beneath`, pins every ancestor.
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a newly owned descriptor above.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    file.set_len(0)?;
    io::Write::write_all(&mut file, bytes)?;
    io::Write::flush(&mut file)
}

#[cfg(unix)]
fn remove_regular_file_beneath_platform(
    root: &fs::File,
    rel: &Path,
    allow_symlink: bool,
) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, io::AsRawFd},
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let lstat = lstat_beneath(&directory, Path::new(name))?;
    if allow_symlink {
        if lstat.is_dir && !lstat.is_symlink {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "beneath path is a directory",
            ));
        }
        if !lstat.is_file && !lstat.is_symlink {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath path is neither a regular file nor a symlink",
            ));
        }
    } else if lstat.is_symlink || !lstat.is_file {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file name contains NUL",
        )
    })?;
    // SAFETY: `directory` is an open, verified directory descriptor beneath `root` and `c_name` is a valid NUL-terminated path segment.
    let rc = unsafe { libc::unlinkat(directory.as_raw_fd(), c_name.as_ptr(), 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let _ = directory.sync_all();
    Ok(())
}

#[cfg(unix)]
fn create_new_regular_file_beneath_platform<F>(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    on_created: F,
) -> io::Result<()>
where
    F: FnOnce() -> io::Result<()>,
{
    use std::{
        ffi::CString,
        os::unix::{
            ffi::OsStrExt,
            io::{AsRawFd, FromRawFd},
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file name contains NUL",
        )
    })?;
    // SAFETY: `directory` is verified beneath `root`; `O_CREAT | O_EXCL | O_NOFOLLOW` creates exclusively.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o666,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is uniquely owned here.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    on_created()?;
    io::Write::write_all(&mut file, bytes)?;
    io::Write::flush(&mut file)
}

#[cfg(unix)]
fn replace_regular_file_if_matches_beneath_platform<F>(
    root: &fs::File,
    rel: &Path,
    expected: &[u8],
    replacement: &[u8],
    on_will_replace: F,
) -> io::Result<Option<Vec<u8>>>
where
    F: FnOnce() -> io::Result<()>,
{
    use std::{
        ffi::CString,
        io::{Read, Seek, SeekFrom, Write},
        os::unix::{
            ffi::OsStrExt,
            fs::MetadataExt,
            io::{AsRawFd, FromRawFd},
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file name contains NUL",
        )
    })?;
    let dir_fd = directory.as_raw_fd();

    // First inspect via `fstatat(AT_SYMLINK_NOFOLLOW)` so hard-linked files
    // (`nlink > 1`) are never opened for in-place write.
    let mut initial_st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is verified beneath `root`; `AT_SYMLINK_NOFOLLOW` never follows symlinks.
    if unsafe {
        libc::fstatat(
            dir_fd,
            c_name.as_ptr(),
            &mut initial_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if (initial_st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }

    // Open read-only first when hard-linked so we never mutate a shared link.
    if initial_st.st_nlink > 1 {
        let rfd = unsafe {
            libc::openat(
                dir_fd,
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if rfd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut rf = unsafe { fs::File::from_raw_fd(rfd) };
        if !rf.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath file path is not a regular file",
            ));
        }
        let mut existing = Vec::new();
        rf.read_to_end(&mut existing)?;
        return Ok(Some(existing));
    }

    // Open single-link regular file read-write with `O_NOFOLLOW | O_NONBLOCK`,
    // serialize via exclusive `flock`, verify the directory entry still points
    // to this exact inode with `nlink == 1`, verify contents equal `expected`,
    // invoke `on_will_replace`, and re-verify before mutating in place on the
    // SAME verified descriptor (no unconditional `renameat` clobbering concurrent edits).
    // SAFETY: `dir_fd` and `c_name` are valid.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c_name.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is uniquely owned here.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    // SAFETY: `file` is a valid open descriptor; `flock` releases automatically on drop.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }

    // Re-check `fstatat` + `nlink == 1` under the lock.
    let mut locked_dir_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd,
            c_name.as_ptr(),
            &mut locked_dir_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let locked_meta = file.metadata()?;
    if locked_meta.nlink() != 1
        || locked_dir_st.st_dev as u64 != locked_meta.dev()
        || locked_dir_st.st_ino as u64 != locked_meta.ino()
    {
        let mut existing = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut existing)?;
        return Ok(Some(existing));
    }

    let mut existing = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_end(&mut existing)?;
    if existing != expected {
        return Ok(Some(existing));
    }

    on_will_replace()?;

    // Final commit-time re-check: verify directory binding, link count, size,
    // and mtime have not drifted before truncating and writing on this descriptor.
    let mut commit_dir_st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir_fd,
            c_name.as_ptr(),
            &mut commit_dir_st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let commit_meta = file.metadata()?;
    if commit_meta.nlink() != 1
        || commit_dir_st.st_dev as u64 != commit_meta.dev()
        || commit_dir_st.st_ino as u64 != commit_meta.ino()
        || commit_meta.len() != locked_meta.len()
        || commit_meta.mtime() != locked_meta.mtime()
        || commit_meta.mtime_nsec() != locked_meta.mtime_nsec()
    {
        let mut current = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut current)?;
        return Ok(Some(current));
    }

    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(replacement)?;
    file.sync_all()?;
    Ok(None)
}

#[cfg(unix)]
fn remove_empty_dir_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, io::AsRawFd},
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath directory path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let lstat = lstat_beneath(&directory, Path::new(name))?;
    if lstat.is_symlink || !lstat.is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path is not a real directory",
        ));
    }
    let c_name = CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath directory name contains NUL",
        )
    })?;
    // SAFETY: `directory` is verified beneath `root`.
    let rc = unsafe { libc::unlinkat(directory.as_raw_fd(), c_name.as_ptr(), libc::AT_REMOVEDIR) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_parent_dir_beneath_unix(
    root: &fs::File,
    parents: &[std::ffi::OsString],
) -> io::Result<fs::File> {
    use std::os::fd::AsRawFd;

    let mut current_dir = dup_file(root)?;
    for parent in parents {
        let c_parent = component_cstring(parent)?;
        // SAFETY: `current_dir` is a valid open directory fd beneath `root`
        // and `c_parent` is a single NUL-terminated component name.
        // `mkdirat` never follows symlinks.
        let rc = unsafe { libc::mkdirat(current_dir.as_raw_fd(), c_parent.as_ptr(), 0o777) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        // Pin the child directory via no-follow beneath open: rejects symlinks and non-dirs.
        current_dir = open_beneath(&current_dir, Path::new(parent))?;
    }
    Ok(current_dir)
}

#[cfg(unix)]
fn ensure_dir_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let parent_dir = ensure_parent_dir_beneath_unix(root, parents)?;
    let c_leaf = component_cstring(leaf)?;
    let create_mode: libc::mode_t = unix_mode.map_or(0o777, |m| (m & 0o7777) as libc::mode_t);
    // SAFETY: `parent_dir` is a valid pinned directory fd beneath `root` and
    // `c_leaf` is a single NUL-terminated component name. Passing `create_mode`
    // directly to `mkdirat` assigns permissions atomically on creation without
    // any follow-up `fchmod` race and never alters an existing entry on EEXIST.
    let rc = unsafe { libc::mkdirat(parent_dir.as_raw_fd(), c_leaf.as_ptr(), create_mode) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    let _dir = open_beneath(&parent_dir, Path::new(leaf))?;
    Ok(())
}

#[cfg(unix)]
struct TempEntryInDirGuard {
    dir_fd: std::os::fd::RawFd,
    name: std::ffi::CString,
    armed: bool,
}

#[cfg(unix)]
impl Drop for TempEntryInDirGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: `dir_fd` remains open for the lifetime of this guard
            // (declared after `current_dir`) and `name` is a valid CString.
            unsafe {
                libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
            }
        }
    }
}

#[cfg(unix)]
fn write_regular_file_atomic_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
    write_content: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    use std::{
        ffi::CString,
        io::Write as _,
        os::fd::{AsRawFd, FromRawFd},
        sync::atomic::{AtomicU64, Ordering},
    };

    static BENEATH_ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let current_dir = ensure_parent_dir_beneath_unix(root, parents)?;
    let check_leaf = |dir: &fs::File| -> io::Result<()> {
        match lstat_beneath(dir, Path::new(leaf)) {
            Ok(meta) if meta.is_symlink => Err(io::Error::other(BeneathReparseOrEscapeError(
                "beneath target leaf is a symlink",
            ))),
            Ok(meta) if meta.is_dir => Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "beneath target leaf is a directory",
            )),
            Ok(meta) if !meta.is_file => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath target leaf is not a regular file",
            )),
            Ok(_) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    };
    check_leaf(&current_dir)?;

    let c_leaf = component_cstring(leaf)?;
    let pid = std::process::id();
    let mut created: Option<(fs::File, CString)> = None;
    for _ in 0..64 {
        let seq = BENEATH_ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".libra-beneath-tmp-{pid}-{seq}");
        let c_tmp = CString::new(tmp_name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath temp filename contains NUL",
            )
        })?;
        // SAFETY: `current_dir` is a verified pinned directory fd beneath `root`,
        // `c_tmp` is a single-component CString, and `O_CREAT | O_EXCL | O_NOFOLLOW`
        // creates a fresh regular file strictly inside `current_dir`.
        let raw_fd = unsafe {
            libc::openat(
                current_dir.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw_fd >= 0 {
            // SAFETY: `raw_fd` is a newly opened exclusive file descriptor.
            let file = unsafe { fs::File::from_raw_fd(raw_fd) };
            created = Some((file, c_tmp));
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    let (mut tmp_file, c_tmp) = created.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary filename attempts in pinned directory",
        )
    })?;
    let mut guard = TempEntryInDirGuard {
        dir_fd: current_dir.as_raw_fd(),
        name: c_tmp,
        armed: true,
    };

    write_content(&mut tmp_file)?;
    tmp_file.flush()?;
    if let Some(mode) = unix_mode {
        // SAFETY: `tmp_file` is our exclusively owned staging descriptor.
        let rc = unsafe { libc::fchmod(tmp_file.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    drop(tmp_file);

    // Re-verify the leaf is not a symlink/directory right before publication.
    check_leaf(&current_dir)?;

    // SAFETY: `guard.name` and `c_leaf` are single-component CStrings inside
    // the same pinned directory fd `current_dir`. `renameat` never follows a
    // destination symlink.
    let rc = unsafe {
        libc::renameat(
            current_dir.as_raw_fd(),
            guard.name.as_ptr(),
            current_dir.as_raw_fd(),
            c_leaf.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    guard.armed = false;
    Ok(())
}

#[cfg(unix)]
fn create_symlink_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    target: &[u8],
) -> io::Result<()> {
    use std::{
        ffi::CString,
        os::fd::AsRawFd,
        sync::atomic::{AtomicU64, Ordering},
    };

    static BENEATH_SYMLINK_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let current_dir = ensure_parent_dir_beneath_unix(root, parents)?;
    match lstat_beneath(&current_dir, Path::new(leaf)) {
        Ok(meta) if meta.is_dir && !meta.is_symlink => {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "beneath symlink leaf is an existing directory",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let c_target = CString::new(target).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath symlink target contains interior NUL",
        )
    })?;
    let c_leaf = component_cstring(leaf)?;
    let pid = std::process::id();
    let mut created_tmp: Option<CString> = None;
    for _ in 0..64 {
        let seq = BENEATH_SYMLINK_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".libra-beneath-sym-{pid}-{seq}");
        let c_tmp = CString::new(tmp_name).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath temp symlink filename contains NUL",
            )
        })?;
        // SAFETY: `current_dir` is a verified pinned directory fd beneath `root`,
        // `c_target` and `c_tmp` are valid NUL-terminated CStrings.
        let rc =
            unsafe { libc::symlinkat(c_target.as_ptr(), current_dir.as_raw_fd(), c_tmp.as_ptr()) };
        if rc == 0 {
            created_tmp = Some(c_tmp);
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    let c_tmp = created_tmp.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted temporary symlink filename attempts in pinned directory",
        )
    })?;
    let mut guard = TempEntryInDirGuard {
        dir_fd: current_dir.as_raw_fd(),
        name: c_tmp,
        armed: true,
    };

    // SAFETY: `guard.name` and `c_leaf` are single-component CStrings inside
    // the same pinned directory fd `current_dir`. `renameat` atomically
    // replaces a file or existing symlink without following it.
    let rc = unsafe {
        libc::renameat(
            current_dir.as_raw_fd(),
            guard.name.as_ptr(),
            current_dir.as_raw_fd(),
            c_leaf.as_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    guard.armed = false;
    Ok(())
}

#[cfg(windows)]
fn write_regular_file_atomic_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
    write_content: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let _ = unix_mode;
    let mut rel = PathBuf::new();
    for parent in parents {
        rel.push(parent);
    }
    rel.push(leaf);
    match lstat_beneath(root, &rel) {
        Ok(meta) if meta.is_symlink => {
            return Err(io::Error::other(BeneathReparseOrEscapeError(
                "beneath target leaf is a symlink",
            )));
        }
        Ok(meta) if meta.is_dir => {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "beneath target leaf is a directory",
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    write_regular_file_atomic_beneath_windows_with(root, parents, leaf, write_content)
}

#[cfg(windows)]
fn create_symlink_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    target: &[u8],
) -> io::Result<()> {
    write_regular_file_atomic_beneath_windows(root, parents, leaf, target)
}

#[cfg(not(any(unix, windows)))]
fn create_symlink_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    target: &[u8],
) -> io::Result<()> {
    let _ = (root, parents, leaf, target);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlink creation is not supported on this platform",
    ))
}

#[cfg(windows)]
fn ensure_dir_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;

    let _ = unix_mode;
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let mut current = dup_file(root)?;
    for component in parents
        .iter()
        .map(std::ffi::OsString::as_os_str)
        .chain(std::iter::once(leaf))
    {
        let current_path = final_path_name(current.as_raw_handle() as HANDLE)?;
        let next_path = current_path.join(component);
        match fs::create_dir(&next_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let next_dir = open_windows_dir_nofollow(&next_path)?;
        assert_handle_beneath(&next_dir, &root_path)?;
        current = next_dir;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn ensure_dir_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
) -> io::Result<()> {
    let _ = (root, parents, leaf, unix_mode);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "beneath directory creation unsupported on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn write_regular_file_atomic_beneath_platform(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    unix_mode: Option<u32>,
    write_content: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let _ = (root, parents, leaf, unix_mode, write_content);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "beneath atomic file write unsupported on this platform",
    ))
}

fn read_symlink_in_dir(
    directory: &fs::File,
    name: &std::ffi::OsStr,
    root: &fs::File,
) -> io::Result<Vec<u8>> {
    let (target, _read) = read_symlink_in_dir_counted(directory, name, root);
    target
}

/// Read one symlink target and report the bytes every attempt returned.
///
/// A target longer than the initial buffer takes more than one `readlinkat`
/// call; the caller's budget must charge the whole work, not only the final
/// target length.
/// Test seam: make the second `readlinkat` attempt of a long target fail.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
static FAIL_READLINK_RETRY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test seam: make the second `readlinkat` attempt of a long target fail.
///
/// Only the bridge fault-injection tests use it, so the dead-code lint is
/// expected in a library build that enables the feature without those tests.
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
#[allow(dead_code)]
pub fn set_fail_readlink_retry_for_test(enabled: bool) {
    FAIL_READLINK_RETRY.store(enabled, std::sync::atomic::Ordering::SeqCst);
}

fn read_symlink_in_dir_counted(
    directory: &fs::File,
    name: &std::ffi::OsStr,
    root: &fs::File,
) -> (io::Result<Vec<u8>>, u64) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        let _ = root;
        let c_name = match component_cstring(name) {
            Ok(name) => name,
            Err(error) => return (Err(error), 0),
        };
        let mut target = vec![0u8; 256];
        let mut read = 0u64;
        loop {
            let size = unsafe {
                libc::readlinkat(
                    directory.as_raw_fd(),
                    c_name.as_ptr(),
                    target.as_mut_ptr().cast(),
                    target.len(),
                )
            };
            if size < 0 {
                return (Err(io::Error::last_os_error()), read);
            }
            let size = size as usize;
            read = read.saturating_add(size as u64);
            if size < target.len() {
                target.truncate(size);
                return (Ok(target), read);
            }
            // The retried attempt fails after the first attempt returned
            // bytes; the caller still charges them.
            #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
            if FAIL_READLINK_RETRY.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return (
                    Err(io::Error::other("injected readlink retry failure")),
                    read,
                );
            }
            let next = target.len().saturating_mul(2);
            if next <= target.len() || next > 16 * 1024 * 1024 {
                return (
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "beneath symlink target is too large",
                    )),
                    read,
                );
            }
            target.resize(next, 0);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;

        let root_path = match final_path_name(root.as_raw_handle() as HANDLE) {
            Ok(path) => path,
            Err(error) => return (Err(error), 0),
        };
        let directory_path = match final_path_name(directory.as_raw_handle() as HANDLE) {
            Ok(path) => path,
            Err(error) => return (Err(error), 0),
        };
        let file = match open_windows_nofollow(&directory_path.join(name), true, false, false) {
            Ok(file) => file,
            Err(error) => return (Err(error), 0),
        };
        if let Err(error) = assert_handle_beneath(&file, &root_path) {
            return (Err(error), 0);
        }
        let target = read_windows_symlink_target(&file);
        let read = target
            .as_ref()
            .map(|target| target.len() as u64)
            .unwrap_or(0);
        (target, read)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (directory, name, root);
        (
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "beneath symlink read unsupported on this platform",
            )),
            0,
        )
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "DeviceIoControl"]
    fn beneath_device_io_control(
        device: windows_sys::Win32::Foundation::HANDLE,
        control_code: u32,
        input_buffer: *const core::ffi::c_void,
        input_size: u32,
        output_buffer: *mut core::ffi::c_void,
        output_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut core::ffi::c_void,
    ) -> i32;
}

/// Read a Windows symlink or junction target from its already-open reparse
/// handle.  The target is metadata, not a pathname to follow; the caller
/// hashes these bytes as Git's symlink blob content.
#[cfg(windows)]
fn read_windows_symlink_target(file: &fs::File) -> io::Result<Vec<u8>> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};

    use windows_sys::Win32::Foundation::HANDLE;

    const FSCTL_GET_REPARSE_POINT: u32 = 589_992;
    const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xa000_0003;
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xa000_000c;
    let mut buffer = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
    let mut bytes_returned = 0u32;
    let succeeded = unsafe {
        beneath_device_io_control(
            file.as_raw_handle() as HANDLE,
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut bytes_returned,
            std::ptr::null_mut(),
        )
    };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    let returned = usize::try_from(bytes_returned).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse record length overflow",
        )
    })?;
    let record = buffer.get(..returned).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse record is larger than the receive buffer",
        )
    })?;
    let read_u16 = |offset: usize| -> io::Result<usize> {
        let end = offset.checked_add(2).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "Windows reparse field overflow")
        })?;
        let bytes = record.get(offset..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows reparse record is truncated",
            )
        })?;
        Ok(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
    };
    let tag_end = 4usize;
    let tag_bytes = record.get(..tag_end).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse record is truncated",
        )
    })?;
    let tag = u32::from_le_bytes([tag_bytes[0], tag_bytes[1], tag_bytes[2], tag_bytes[3]]);
    let data_len = read_u16(4)?;
    let record_len = 8usize.checked_add(data_len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse record length overflow",
        )
    })?;
    let record = record.get(..record_len).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse record data is truncated",
        )
    })?;
    let path_buffer_offset = match tag {
        IO_REPARSE_TAG_SYMLINK if data_len >= 12 => 20usize,
        IO_REPARSE_TAG_MOUNT_POINT if data_len >= 8 => 16usize,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported Windows reparse tag",
            ));
        }
    };
    let substitute_offset = read_u16(8)?;
    let substitute_len = read_u16(10)?;
    let print_offset = read_u16(12)?;
    let print_len = read_u16(14)?;
    if substitute_offset % 2 != 0
        || substitute_len % 2 != 0
        || print_offset % 2 != 0
        || print_len % 2 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse target has an unaligned UTF-16 range",
        ));
    }
    let range = |offset: usize, len: usize| -> io::Result<&[u8]> {
        let start = path_buffer_offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows reparse target overflow",
            )
        })?;
        let end = start.checked_add(len).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows reparse target overflow",
            )
        })?;
        record.get(start..end).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Windows reparse target is outside the record",
            )
        })
    };
    let target_bytes = if print_len != 0 {
        range(print_offset, print_len)?
    } else {
        range(substitute_offset, substitute_len)?
    };
    let mut wide = Vec::with_capacity(target_bytes.len() / 2);
    for chunk in target_bytes.as_chunks::<2>().0 {
        wide.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    if target_bytes.len() % 2 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows reparse target has an odd UTF-16 byte length",
        ));
    }
    Ok(std::ffi::OsString::from_wide(&wide)
        .to_string_lossy()
        .as_bytes()
        .to_vec())
}

/// Marker presence (`.libra` / `.git`) via no-follow lookup under `rel`.
pub fn marker_present_beneath(root: &fs::File, rel: &Path) -> io::Result<bool> {
    let dir = open_beneath(root, rel)?;
    for marker in [crate::utils::util::ROOT_DIR, crate::utils::util::GIT_DIR] {
        match fstatat_nofollow(&dir, std::ffi::OsStr::new(marker)) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Read a regular file `name` under `dir_rel` without following symlinks.
///
/// Used for `.gitignore` / `.libraignore` so ignore resolution cannot follow
/// a post-listing directory→symlink swap. Missing files are `NotFound`.
pub fn read_regular_file_beneath(
    worktree_root: &Path,
    dir_rel: &Path,
    name: &std::ffi::OsStr,
) -> io::Result<Vec<u8>> {
    let root = open_root(worktree_root)?;
    let dir = if is_root_rel(dir_rel) {
        dup_file(&root)?
    } else {
        open_beneath(&root, dir_rel)?
    };
    read_regular_file_in_dir(&dir, name)
}

fn read_regular_file_in_dir(dir: &fs::File, name: &std::ffi::OsStr) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        let c_name = component_cstring(name)?;
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if meta.file_type().is_symlink() || meta.is_dir() {
            return Err(io::Error::other(
                "beneath ignore source is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::BufReader::new(file), &mut bytes)?;
        Ok(bytes)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;
        let dir_path = final_path_name(dir.as_raw_handle() as HANDLE)?;
        let file = open_windows_nofollow(&dir_path.join(name), false, false, true)?;
        let root_path = final_path_name(dir.as_raw_handle() as HANDLE)?;
        assert_handle_beneath(
            &file,
            &crate::utils::util::strip_verbatim_prefix(&root_path),
        )?;
        let meta = file.metadata()?;
        if meta.is_dir() {
            return Err(io::Error::other(
                "beneath ignore source is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::BufReader::new(file), &mut bytes)?;
        Ok(bytes)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (dir, name);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "beneath ignore read unsupported on this platform",
        ))
    }
}

/// `read_dir` via the directory fd already opened beneath the root.
pub fn read_dir_fd(dir: fs::File) -> io::Result<FdReadDir> {
    FdReadDir::new(dir)
}

/// Portable lstat snapshot (Metadata cannot be built from `libc::stat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawLstat {
    pub is_symlink: bool,
    pub is_dir: bool,
    pub is_file: bool,
    pub len: u64,
    pub mode: u32,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
}

impl RawLstat {
    pub fn from_metadata(meta: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ft = meta.file_type();
            Ok(Self {
                is_symlink: ft.is_symlink(),
                is_dir: meta.is_dir(),
                is_file: meta.is_file() && !ft.is_symlink(),
                len: meta.len(),
                mode: meta.mode(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
            })
        }
        #[cfg(not(unix))]
        {
            let ft = meta.file_type();
            let mtime = meta.modified().ok();
            let ctime = meta.created().ok().or(mtime);
            let (ctime_sec, ctime_nsec) = system_time_parts(ctime);
            let (mtime_sec, mtime_nsec) = system_time_parts(mtime);
            Ok(Self {
                is_symlink: ft.is_symlink(),
                is_dir: meta.is_dir(),
                is_file: meta.is_file() && !ft.is_symlink(),
                len: meta.len(),
                mode: 0,
                ctime_sec,
                ctime_nsec,
                mtime_sec,
                mtime_nsec,
            })
        }
    }

    #[cfg(unix)]
    fn from_libc_stat(stat: &libc::stat) -> Self {
        let mode = stat.st_mode;
        let is_symlink = (mode & libc::S_IFMT) == libc::S_IFLNK;
        let is_dir = (mode & libc::S_IFMT) == libc::S_IFDIR;
        let is_file = (mode & libc::S_IFMT) == libc::S_IFREG;
        Self {
            is_symlink,
            is_dir,
            is_file: is_file && !is_symlink,
            len: stat.st_size as u64,
            mode: {
                #[cfg(target_os = "linux")]
                {
                    mode
                }
                #[cfg(not(target_os = "linux"))]
                {
                    mode as u32
                }
            },
            ctime_sec: stat.st_ctime,
            ctime_nsec: ctime_nsec(stat),
            mtime_sec: stat.st_mtime,
            mtime_nsec: mtime_nsec(stat),
        }
    }
}

#[cfg(unix)]
fn ctime_nsec(stat: &libc::stat) -> i64 {
    // The Rust `libc` crate flattens Darwin's `st_ctimespec` into
    // `st_ctime`/`st_ctime_nsec` (same names as Linux); `st_ctimespec`
    // does not exist on `libc::stat` there — the aarch64-apple-darwin
    // release build of v0.20.0 was the first cross-target compile since
    // WIO-02 landed and failed on exactly this field (W5-09).
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    {
        stat.st_ctime_nsec
    }
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        stat.st_ctim.tv_nsec
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        let _ = stat;
        0
    }
}

#[cfg(unix)]
fn mtime_nsec(stat: &libc::stat) -> i64 {
    // See `ctime_nsec`: libc flattens Darwin's timespec pair to
    // `st_mtime`/`st_mtime_nsec`.
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "ios"))]
    {
        stat.st_mtime_nsec
    }
    #[cfg(any(
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        stat.st_mtim.tv_nsec
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    {
        let _ = stat;
        0
    }
}

#[cfg(not(unix))]
fn system_time_parts(time: Option<std::time::SystemTime>) -> (i64, i64) {
    use std::time::UNIX_EPOCH;
    let Some(time) = time else {
        return (0, 0);
    };
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (
            duration.as_secs() as i64,
            i64::from(duration.subsec_nanos()),
        ),
        Err(_) => (0, 0),
    }
}

/// Handle-bound Windows directory stream (`GetFileInformationByHandleEx`).
#[cfg(not(unix))]
struct WindowsDirStream {
    _file: fs::File,
    handle: windows_sys::Win32::Foundation::HANDLE,
    buffer: Vec<u8>,
    pos: usize,
    restart: bool,
    done: bool,
}

/// Streaming directory iterator over an already-opened directory fd.
pub struct FdReadDir {
    #[cfg(unix)]
    dir: *mut libc::DIR,
    #[cfg(not(unix))]
    win: WindowsDirStream,
}

// SAFETY: `DIR*` is used from a single worker thread; the iterator is not shared.
#[cfg(unix)]
unsafe impl Send for FdReadDir {}

impl FdReadDir {
    fn new(dir: fs::File) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, IntoRawFd};
            // `open_root` returns `dup` of a thread-local cached directory fd.
            // On Unix, `dup` shares the open-file offset with the cache, so a
            // prior `fdopendir`/`readdir` that drained the description would
            // make the next listing look empty (WIO-02 probe regression).
            // Rewind before handing the fd to `fdopendir`.
            if unsafe { libc::lseek(dir.as_raw_fd(), 0, libc::SEEK_SET) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = dir.into_raw_fd();
            let ptr = unsafe { libc::fdopendir(fd) };
            if ptr.is_null() {
                let error = io::Error::last_os_error();
                unsafe {
                    libc::close(fd);
                }
                return Err(error);
            }
            Ok(Self { dir: ptr })
        }
        #[cfg(not(unix))]
        {
            use std::os::windows::io::AsRawHandle;

            use windows_sys::Win32::Foundation::HANDLE;
            let handle = dir.as_raw_handle() as HANDLE;
            let buffer = vec![0u8; 16 * 1024];
            let pos = buffer.len();
            Ok(Self {
                win: WindowsDirStream {
                    _file: dir,
                    handle,
                    buffer,
                    pos,
                    restart: true,
                    done: false,
                },
            })
        }
    }
}

#[cfg(unix)]
impl Drop for FdReadDir {
    fn drop(&mut self) {
        if !self.dir.is_null() {
            unsafe {
                libc::closedir(self.dir);
            }
            self.dir = std::ptr::null_mut();
        }
    }
}

/// One `readdir` record with `d_type` when the filesystem provides it.
#[derive(Debug)]
pub struct FdDirent {
    pub name: std::ffi::OsString,
    pub d_type: u8,
}

#[cfg(not(unix))]
impl WindowsDirStream {
    fn next(&mut self) -> Option<io::Result<FdDirent>> {
        loop {
            if self.done {
                return None;
            }
            if self.pos >= self.buffer.len() {
                if let Err(error) = self.refill() {
                    return Some(Err(error));
                }
                if self.done {
                    return None;
                }
            }
            match self.parse_one() {
                Ok(Some(entry)) => {
                    if entry.name == "." || entry.name == ".." {
                        continue;
                    }
                    return Some(Ok(entry));
                }
                Ok(None) => continue,
                Err(error) => return Some(Err(error)),
            }
        }
    }

    fn refill(&mut self) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
        const FILE_FULL_DIRECTORY_INFO: i32 = 14;
        const FILE_FULL_DIRECTORY_RESTART_INFO: i32 = 15;
        let class = if self.restart {
            FILE_FULL_DIRECTORY_RESTART_INFO
        } else {
            FILE_FULL_DIRECTORY_INFO
        };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle,
                class,
                self.buffer.as_mut_ptr().cast(),
                self.buffer.len() as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(18) {
                self.done = true;
                return Ok(());
            }
            return Err(error);
        }
        self.restart = false;
        self.pos = 0;
        Ok(())
    }

    fn parse_one(&mut self) -> io::Result<Option<FdDirent>> {
        const HEADER: usize = 68;
        if self.pos + HEADER > self.buffer.len() {
            self.pos = self.buffer.len();
            return Ok(None);
        }
        let next_offset = u32::from_le_bytes(
            self.buffer[self.pos..self.pos + 4]
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "dir info offset"))?,
        ) as usize;
        let attrs = u32::from_le_bytes(
            self.buffer[self.pos + 56..self.pos + 60]
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "dir info attrs"))?,
        );
        let name_len = u32::from_le_bytes(
            self.buffer[self.pos + 60..self.pos + 64]
                .try_into()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "dir info name len"))?,
        ) as usize;
        let name_off = self.pos + HEADER;
        if name_off + name_len > self.buffer.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated directory info name",
            ));
        }
        let mut wide = Vec::with_capacity(name_len / 2);
        let mut index = 0;
        while index + 1 < name_len {
            wide.push(u16::from_le_bytes([
                self.buffer[name_off + index],
                self.buffer[name_off + index + 1],
            ]));
            index += 2;
        }
        use std::os::windows::ffi::OsStringExt;
        let name = std::ffi::OsString::from_wide(&wide);
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let d_type = if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            10
        } else if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
            4
        } else {
            8
        };
        if next_offset == 0 {
            self.pos = self.buffer.len();
        } else {
            self.pos += next_offset;
        }
        Ok(Some(FdDirent { name, d_type }))
    }
}

impl Iterator for FdReadDir {
    type Item = io::Result<FdDirent>;

    fn next(&mut self) -> Option<Self::Item> {
        #[cfg(unix)]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
            loop {
                clear_errno();
                let entry = unsafe { libc::readdir(self.dir) };
                if entry.is_null() {
                    let err = last_errno();
                    if err == 0 {
                        return None;
                    }
                    return Some(Err(io::Error::from_raw_os_error(err)));
                }
                let c_name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
                let bytes = c_name.to_bytes();
                if bytes == b"." || bytes == b".." {
                    continue;
                }
                let d_type = unsafe { (*entry).d_type };
                return Some(Ok(FdDirent {
                    name: OsStr::from_bytes(bytes).to_os_string(),
                    d_type,
                }));
            }
        }
        #[cfg(not(unix))]
        {
            self.win.next()
        }
    }
}

fn is_root_rel(rel: &Path) -> bool {
    rel.as_os_str().is_empty()
        || rel == Path::new(".")
        || rel
            .components()
            .all(|component| matches!(component, Component::CurDir))
}

fn reject_dotdot(rel: &Path) -> io::Result<()> {
    for component in rel.components() {
        match component {
            Component::CurDir | Component::Normal(_) => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path must not contain '..' or a prefix",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rel_cstring(rel: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(rel.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path contains interior NUL",
        )
    })
}

#[cfg(unix)]
fn component_cstring(name: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath component contains interior NUL",
        )
    })
}

#[cfg(unix)]
fn clear_errno() {
    unsafe {
        *errno_location() = 0;
    }
}

#[cfg(unix)]
fn errno_location() -> *mut libc::c_int {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "emscripten",
        target_os = "hurd",
        target_os = "fuchsia",
        target_os = "redox",
    ))]
    {
        unsafe { libc::__errno_location() }
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
    ))]
    {
        unsafe { libc::__error() }
    }
    #[cfg(any(target_os = "solaris", target_os = "illumos"))]
    {
        unsafe { libc::___errno() }
    }
    #[cfg(all(
        unix,
        not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "emscripten",
            target_os = "hurd",
            target_os = "fuchsia",
            target_os = "redox",
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly",
            target_os = "solaris",
            target_os = "illumos",
        ))
    ))]
    {
        // Remaining Unix targets (e.g. Haiku) still need a zeroed errno
        // before readdir so EOF is not misread as an I/O error.
        unsafe extern "C" {
            fn __errno() -> *mut libc::c_int;
        }
        unsafe { __errno() }
    }
}

#[cfg(unix)]
fn last_errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[cfg(unix)]
fn dup_file(file: &fs::File) -> io::Result<fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let fd = unsafe { libc::dup(file.as_raw_fd()) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn dup_file(file: &fs::File) -> io::Result<fs::File> {
    file.try_clone()
}

#[cfg(unix)]
fn open_beneath_openat_walk(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut current = dup_file(root)?;
    for component in rel.components() {
        let name = match component {
            Component::CurDir => continue,
            Component::Normal(name) => name,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path must not contain '..' or a prefix",
                ));
            }
        };
        let c_name = component_cstring(name)?;
        let next = unsafe {
            libc::openat(
                current.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next < 0 {
            return Err(io::Error::last_os_error());
        }
        current = unsafe { fs::File::from_raw_fd(next) };
    }
    Ok(current)
}

#[cfg(target_os = "linux")]
fn open_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let c_rel = rel_cstring(rel)?;
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let mut how = OpenHow {
        flags: (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            c_rel.as_ptr(),
            &mut how as *mut OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EOPNOTSUPP) | Some(libc::EPERM)
        ) {
            return open_beneath_openat_walk(root, rel);
        }
        return Err(error);
    }
    Ok(unsafe { fs::File::from_raw_fd(fd as i32) })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn open_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    open_beneath_openat_walk(root, rel)
}

#[cfg(windows)]
fn open_windows_dir_nofollow(path: &Path) -> io::Result<fs::File> {
    open_windows_nofollow(path, false, true, false)
}

/// Open `path` with `FILE_FLAG_OPEN_REPARSE_POINT` (final component only).
/// Intermediate reparse points are not followed when callers walk one
/// component at a time. `allow_reparse_leaf` keeps a final symlink/junction
/// as the opened object; `require_dir` rejects non-directories.
#[cfg(windows)]
fn open_windows_nofollow(
    path: &Path,
    allow_reparse_leaf: bool,
    require_dir: bool,
    read_data: bool,
) -> io::Result<fs::File> {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
            FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, GetFileInformationByHandle, OPEN_EXISTING, SYNCHRONIZE,
        },
    };

    let wide = wide_path(path)?;
    let desired_access = if require_dir {
        FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE
    } else if read_data {
        FILE_READ_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE
    } else {
        // Leaf lstat must not demand FILE_READ_DATA (aliased with
        // FILE_LIST_DIRECTORY) — attribute-only ACLs previously worked via
        // symlink_metadata and must keep working under beneath.
        FILE_READ_ATTRIBUTES | SYNCHRONIZE
    };
    // Directory pins omit FILE_SHARE_DELETE so the cached root or a traversed
    // ancestor cannot be renamed/removed while it is held. Keep write sharing
    // so normal child create/delete/rename operations still work. Leaf handles
    // retain full sharing and may be replaced by atomic writers.
    let share_access = if require_dir && !allow_reparse_leaf && !read_data {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    };
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            desired_access,
            share_access,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if !allow_reparse_leaf && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other(BeneathReparseOrEscapeError(
            "beneath open hit a reparse point",
        )));
    }
    if require_dir && info.dwFileAttributes & 0x10 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "status beneath path is not a directory",
        ));
    }
    Ok(fs::File::from(owned))
}

#[cfg(windows)]
fn write_regular_file_beneath_platform(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    create: bool,
) -> io::Result<()> {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
            GetFileInformationByHandle, OPEN_ALWAYS, OPEN_EXISTING, SYNCHRONIZE,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
    let wide = wide_path(&directory_path.join(name))?;
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            if create { OPEN_ALWAYS } else { OPEN_EXISTING },
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & 0x10 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    let mut file = fs::File::from(owned);
    assert_handle_beneath(&file, &root_path)?;
    file.set_len(0)?;
    io::Write::write_all(&mut file, bytes)?;
    io::Write::flush(&mut file)
}

#[cfg(windows)]
fn remove_regular_file_beneath_platform(
    root: &fs::File,
    rel: &Path,
    allow_symlink: bool,
) -> io::Result<()> {
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_WRITE_ATTRIBUTES, GetFileInformationByHandle, OPEN_EXISTING,
            SYNCHRONIZE,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
    let wide = wide_path(&directory_path.join(name))?;
    // Deny `FILE_SHARE_DELETE` and `FILE_SHARE_WRITE` so no concurrent process
    // can rename, move, or mutate the target after `assert_handle_beneath`
    // verifies containment and before `FileDispositionInfo` marks deletion.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let is_reparse = info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    let is_dir = info.dwFileAttributes & 0x10 != 0;
    if allow_symlink {
        if is_dir && !is_reparse {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "beneath path is a directory",
            ));
        }
    } else if is_reparse || is_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    let file = fs::File::from(owned);
    assert_handle_beneath(&file, &root_path)?;
    crate::utils::windows_fs::delete_file_handle_ignoring_readonly(&file)
}

#[cfg(windows)]
fn create_new_regular_file_beneath_platform<F>(
    root: &fs::File,
    rel: &Path,
    bytes: &[u8],
    on_created: F,
) -> io::Result<()>
where
    F: FnOnce() -> io::Result<()>,
{
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ, FILE_WRITE_DATA, GetFileInformationByHandle, SYNCHRONIZE,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
    let wide = wide_path(&directory_path.join(name))?;
    // Deny `FILE_SHARE_DELETE` and `FILE_SHARE_WRITE` so the newly created file
    // cannot be renamed out of the pinned root or modified between
    // `assert_handle_beneath` and writing `bytes`.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ,
            ptr::null(),
            CREATE_NEW,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & 0x10 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    let mut file = fs::File::from(owned);
    assert_handle_beneath(&file, &root_path)?;
    on_created()?;
    io::Write::write_all(&mut file, bytes)?;
    io::Write::flush(&mut file)
}

#[cfg(windows)]
fn replace_regular_file_if_matches_beneath_platform<F>(
    root: &fs::File,
    rel: &Path,
    expected: &[u8],
    replacement: &[u8],
    on_will_replace: F,
) -> io::Result<Option<Vec<u8>>>
where
    F: FnOnce() -> io::Result<()>,
{
    use std::{
        io::{Read, Seek, SeekFrom, Write},
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_READ_DATA, FILE_SHARE_READ, FILE_WRITE_DATA, GetFileInformationByHandle,
            OPEN_EXISTING, SYNCHRONIZE,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
    let wide = wide_path(&directory_path.join(name))?;
    // Open with exclusive write share (`FILE_SHARE_READ` only) so no concurrent
    // writer or rename can mutate or swap the file between read and conditional rewrite.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & 0x10 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath file path is not a regular file",
        ));
    }
    let mut file = fs::File::from(owned);
    assert_handle_beneath(&file, &root_path)?;
    let mut existing = Vec::new();
    file.read_to_end(&mut existing)?;
    if existing != expected {
        return Ok(Some(existing));
    }
    on_will_replace()?;
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(replacement)?;
    file.flush()?;
    Ok(None)
}

#[cfg(windows)]
fn remove_empty_dir_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<()> {
    use std::{
        mem::size_of,
        os::windows::io::{AsRawHandle, FromRawHandle},
        ptr,
    };

    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FileDispositionInfo, GetFileInformationByHandle,
            OPEN_EXISTING, SYNCHRONIZE, SetFileInformationByHandle,
        },
    };

    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath directory path has no final component",
        )
    })?;
    let directory = match parent {
        Some(parent) => open_beneath(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let directory_path = final_path_name(directory.as_raw_handle() as HANDLE)?;
    let wide = wide_path(&directory_path.join(name))?;
    // Deny `FILE_SHARE_DELETE` and `FILE_SHARE_WRITE` so no concurrent process
    // can rename, move, or mutate the target after `assert_handle_beneath`
    // verifies containment and before `FileDispositionInfo` marks deletion.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle as _) };
    let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    let ok = unsafe { GetFileInformationByHandle(owned.as_raw_handle() as HANDLE, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & 0x10 == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path is not a real directory",
        ));
    }
    let file = fs::File::from(owned);
    assert_handle_beneath(&file, &root_path)?;
    let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
    let set_ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&disp as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if set_ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically materialize a regular file beneath a pinned directory handle
/// `root` on Windows using strictly handle-relative NT syscalls
/// (`NtCreateFile` and `NtSetInformationFile`), without ever re-resolving any
/// ancestor pathname from strings.
///
/// Every parent directory creation/open, empty leaf directory removal,
/// exclusive staging temp-file creation, and final atomic rename uses
/// `RootDirectory = <pinned parent handle>` and `FILE_OPEN_REPARSE_POINT`, so a
/// concurrent rename of the worktree root (even when `root` was opened with
/// `FILE_SHARE_DELETE`) followed by junction/symlink replacement can never
/// redirect writes outside the original pinned directory tree.
#[cfg(windows)]
pub fn write_regular_file_atomic_beneath_windows(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    content: &[u8],
) -> io::Result<()> {
    write_regular_file_atomic_beneath_windows_with(root, parents, leaf, |file| {
        io::Write::write_all(file, content)
    })
}

#[cfg(windows)]
fn write_regular_file_atomic_beneath_windows_with(
    root: &fs::File,
    parents: &[std::ffi::OsString],
    leaf: &std::ffi::OsStr,
    write_content: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    use std::{
        io::Write as _,
        mem::{offset_of, size_of},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle},
        },
        ptr,
        sync::atomic::{AtomicU64, Ordering},
    };

    use windows_sys::{
        Wdk::{
            Foundation::OBJECT_ATTRIBUTES,
            Storage::FileSystem::{
                FILE_CREATE, FILE_DIRECTORY_FILE, FILE_DISPOSITION_DELETE,
                FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFORMATION,
                FILE_DISPOSITION_INFORMATION_EX, FILE_DISPOSITION_POSIX_SEMANTICS,
                FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
                FILE_RENAME_IGNORE_READONLY_ATTRIBUTE, FILE_RENAME_INFORMATION,
                FILE_RENAME_INFORMATION_0, FILE_RENAME_POSIX_SEMANTICS,
                FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
                FileDispositionInformation, FileDispositionInformationEx, FileRenameInformation,
                FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
            },
        },
        Win32::{
            Foundation::{
                GENERIC_WRITE, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
                RtlNtStatusToDosError, STATUS_DIRECTORY_NOT_EMPTY, STATUS_INVALID_INFO_CLASS,
                STATUS_INVALID_PARAMETER, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
                STATUS_OBJECT_NAME_NOT_FOUND, STATUS_REPARSE_POINT_ENCOUNTERED, UNICODE_STRING,
            },
            Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_DIRECTORY,
                FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY,
                FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                FILE_TYPE_DISK, GetFileInformationByHandle, GetFileType, SYNCHRONIZE,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    static WINDOWS_ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct NtOpenSpec {
        desired_access: u32,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        obj_attributes: u32,
    }

    fn ntstatus_to_io_error(status: NTSTATUS) -> io::Error {
        if status == STATUS_OBJECT_NAME_COLLISION {
            return io::Error::new(io::ErrorKind::AlreadyExists, "object name collision");
        }
        if status == STATUS_OBJECT_NAME_NOT_FOUND {
            return io::Error::new(io::ErrorKind::NotFound, "object name not found");
        }
        if status == STATUS_DIRECTORY_NOT_EMPTY {
            return io::Error::new(io::ErrorKind::DirectoryNotEmpty, "directory not empty");
        }
        if status == STATUS_REPARSE_POINT_ENCOUNTERED {
            return io::Error::other(BeneathReparseOrEscapeError(
                "beneath operation encountered a reparse point",
            ));
        }
        // SAFETY: `RtlNtStatusToDosError` converts any NTSTATUS value to a Win32 error code.
        let win32 = unsafe { RtlNtStatusToDosError(status) };
        io::Error::from_raw_os_error(win32 as i32)
    }

    fn encode_nt_single_component(name: &std::ffi::OsStr) -> io::Result<(Vec<u16>, u16)> {
        let wide: Vec<u16> = name.encode_wide().collect();
        if wide.is_empty()
            || wide == [b'.' as u16]
            || wide == [b'.' as u16, b'.' as u16]
            || wide
                .iter()
                .any(|&u| u == 0 || u == b'\\' as u16 || u == b'/' as u16 || u == b':' as u16)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath path component is not a single valid Windows filename",
            ));
        }
        let byte_len = wide
            .len()
            .checked_mul(2)
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path component exceeds Windows UNICODE_STRING limit",
                )
            })?;
        Ok((wide, byte_len))
    }

    fn handle_file_info(file: &fs::File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        let mut info = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
        // SAFETY: `file` is a live Windows handle and `info` is valid writable storage.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    fn assert_disk_handle(file: &fs::File) -> io::Result<()> {
        // SAFETY: `GetFileType` only inspects the live handle.
        if unsafe { GetFileType(file.as_raw_handle() as HANDLE) } != FILE_TYPE_DISK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath handle must refer to a disk file or directory",
            ));
        }
        Ok(())
    }

    fn nt_open_relative(
        parent: &fs::File,
        wide_name: &[u16],
        byte_len: u16,
        spec: NtOpenSpec,
    ) -> Result<fs::File, NTSTATUS> {
        let mut name_buf = wide_name.to_vec();
        let unicode = UNICODE_STRING {
            Length: byte_len,
            MaximumLength: byte_len,
            Buffer: name_buf.as_mut_ptr(),
        };
        let attrs = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle() as HANDLE,
            ObjectName: &unicode,
            Attributes: spec.obj_attributes,
            SecurityDescriptor: ptr::null(),
            SecurityQualityOfService: ptr::null(),
        };
        let mut iosb = IO_STATUS_BLOCK::default();
        let mut raw_handle: HANDLE = ptr::null_mut();
        // SAFETY: `parent` is a valid directory handle and `name_buf`, `unicode`, `attrs`,
        // `iosb`, and `raw_handle` remain live for the duration of the synchronous syscall.
        let status = unsafe {
            NtCreateFile(
                &mut raw_handle,
                spec.desired_access,
                &attrs,
                &mut iosb,
                ptr::null(),
                spec.file_attributes,
                spec.share_access,
                spec.create_disposition,
                spec.create_options,
                ptr::null(),
                0,
            )
        };
        if status < 0 {
            return Err(status);
        }
        // SAFETY: `raw_handle` is a newly opened kernel handle owned exclusively by us.
        Ok(unsafe { fs::File::from_raw_handle(raw_handle as _) })
    }

    fn delete_handle_posix_or_legacy(file: &fs::File) -> Result<(), NTSTATUS> {
        let disp_ex = FILE_DISPOSITION_INFORMATION_EX {
            Flags: FILE_DISPOSITION_DELETE
                | FILE_DISPOSITION_POSIX_SEMANTICS
                | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
        };
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: `file` is a valid owned handle with `DELETE` access and `disp_ex` is valid.
        let status = unsafe {
            NtSetInformationFile(
                file.as_raw_handle() as HANDLE,
                &mut iosb,
                (&disp_ex as *const FILE_DISPOSITION_INFORMATION_EX).cast(),
                size_of::<FILE_DISPOSITION_INFORMATION_EX>() as u32,
                FileDispositionInformationEx,
            )
        };
        if status >= 0 {
            return Ok(());
        }
        if status == STATUS_INVALID_INFO_CLASS
            || status == STATUS_INVALID_PARAMETER
            || status == STATUS_NOT_SUPPORTED
        {
            let disp = FILE_DISPOSITION_INFORMATION { DeleteFile: true };
            let mut fallback_iosb = IO_STATUS_BLOCK::default();
            // SAFETY: `file` is a valid owned handle with `DELETE` access and `disp` is valid.
            let fallback_status = unsafe {
                NtSetInformationFile(
                    file.as_raw_handle() as HANDLE,
                    &mut fallback_iosb,
                    (&disp as *const FILE_DISPOSITION_INFORMATION).cast(),
                    size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
                    FileDispositionInformation,
                )
            };
            if fallback_status >= 0 {
                return Ok(());
            }
            return Err(fallback_status);
        }
        Err(status)
    }

    fn rename_handle_relative(
        file: &fs::File,
        parent_dir: &fs::File,
        leaf_wide: &[u16],
        leaf_byte_len: u16,
    ) -> Result<(), NTSTATUS> {
        let file_name_bytes = u32::from(leaf_byte_len);
        let header_offset = offset_of!(FILE_RENAME_INFORMATION, FileName);
        let Some(total_bytes) = header_offset
            .checked_add(file_name_bytes as usize)
            .map(|n| n.max(size_of::<FILE_RENAME_INFORMATION>()))
        else {
            return Err(STATUS_INVALID_PARAMETER);
        };
        let Ok(total_bytes_u32) = u32::try_from(total_bytes) else {
            return Err(STATUS_INVALID_PARAMETER);
        };
        let mut aligned = vec![0usize; total_bytes.div_ceil(size_of::<usize>())];
        let base_ptr = aligned.as_mut_ptr().cast::<u8>();
        let mut iosb = IO_STATUS_BLOCK::default();

        // SAFETY: `aligned` is `usize`-aligned and sized for `FILE_RENAME_INFORMATION` plus
        // `leaf_wide`; both `file` and `parent_dir` remain live for the synchronous syscall.
        let status = unsafe {
            let info_ptr = base_ptr.cast::<FILE_RENAME_INFORMATION>();
            ptr::write(
                info_ptr,
                FILE_RENAME_INFORMATION {
                    Anonymous: FILE_RENAME_INFORMATION_0 {
                        Flags: FILE_RENAME_REPLACE_IF_EXISTS
                            | FILE_RENAME_POSIX_SEMANTICS
                            | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE,
                    },
                    RootDirectory: parent_dir.as_raw_handle() as HANDLE,
                    FileNameLength: file_name_bytes,
                    FileName: [0],
                },
            );
            let name_dst = base_ptr.add(header_offset).cast::<u16>();
            ptr::copy_nonoverlapping(leaf_wide.as_ptr(), name_dst, leaf_wide.len());

            NtSetInformationFile(
                file.as_raw_handle() as HANDLE,
                &mut iosb,
                base_ptr.cast(),
                total_bytes_u32,
                FileRenameInformationEx,
            )
        };
        if status >= 0 {
            return Ok(());
        }
        if status == STATUS_INVALID_INFO_CLASS
            || status == STATUS_INVALID_PARAMETER
            || status == STATUS_NOT_SUPPORTED
        {
            let mut fallback_iosb = IO_STATUS_BLOCK::default();
            // SAFETY: same aligned buffer and live handles; switches union field to legacy boolean.
            let fallback_status = unsafe {
                let info_ptr = base_ptr.cast::<FILE_RENAME_INFORMATION>();
                (*info_ptr).Anonymous = FILE_RENAME_INFORMATION_0 {
                    ReplaceIfExists: true,
                };
                NtSetInformationFile(
                    file.as_raw_handle() as HANDLE,
                    &mut fallback_iosb,
                    base_ptr.cast(),
                    total_bytes_u32,
                    FileRenameInformation,
                )
            };
            if fallback_status >= 0 {
                return Ok(());
            }
            return Err(fallback_status);
        }
        Err(status)
    }

    struct TempHandleGuard {
        file: fs::File,
        published: bool,
    }

    impl Drop for TempHandleGuard {
        fn drop(&mut self) {
            if !self.published {
                let _ = delete_handle_posix_or_legacy(&self.file);
            }
        }
    }

    let mut current_dir = dup_file(root)?;
    assert_disk_handle(&current_dir)?;
    let root_info = handle_file_info(&current_dir)?;
    if (root_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::other(BeneathReparseOrEscapeError(
            "beneath root is a reparse point",
        )));
    }
    if (root_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "beneath root is not a directory",
        ));
    }

    // Walk and create parent directories strictly relative to each pinned
    // directory handle, retaining every ancestor handle without
    // `FILE_SHARE_DELETE` until publication finishes.
    let mut pinned_ancestors = Vec::with_capacity(parents.len());
    for parent in parents {
        let (parent_wide, parent_byte_len) = encode_nt_single_component(parent)?;
        let dir_spec = |disposition| NtOpenSpec {
            desired_access: FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            file_attributes: FILE_ATTRIBUTE_DIRECTORY,
            share_access: FILE_SHARE_READ | FILE_SHARE_WRITE,
            create_disposition: disposition,
            create_options: FILE_DIRECTORY_FILE
                | FILE_OPEN_REPARSE_POINT
                | FILE_SYNCHRONOUS_IO_NONALERT,
            obj_attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        };
        let next_dir = match nt_open_relative(
            &current_dir,
            &parent_wide,
            parent_byte_len,
            dir_spec(FILE_CREATE),
        ) {
            Ok(dir) => dir,
            Err(STATUS_OBJECT_NAME_COLLISION) => nt_open_relative(
                &current_dir,
                &parent_wide,
                parent_byte_len,
                dir_spec(FILE_OPEN),
            )
            .map_err(ntstatus_to_io_error)?,
            Err(status) => return Err(ntstatus_to_io_error(status)),
        };
        assert_disk_handle(&next_dir)?;
        let info = handle_file_info(&next_dir)?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(io::Error::other(BeneathReparseOrEscapeError(
                "beneath parent component is a reparse point",
            )));
        }
        if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "beneath parent component is not a directory",
            ));
        }
        pinned_ancestors.push(current_dir);
        current_dir = next_dir;
    }

    let (leaf_wide, leaf_byte_len) = encode_nt_single_component(leaf)?;
    let mut leaf_was_dir_reparse = false;
    match nt_open_relative(
        &current_dir,
        &leaf_wide,
        leaf_byte_len,
        NtOpenSpec {
            desired_access: FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            file_attributes: 0,
            share_access: FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            create_disposition: FILE_OPEN,
            create_options: FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            obj_attributes: OBJ_CASE_INSENSITIVE,
        },
    ) {
        Ok(existing) => {
            let info = handle_file_info(&existing)?;
            drop(existing);
            let is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            let is_reparse = (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
            if is_dir && !is_reparse {
                let leaf_dir = nt_open_relative(
                    &current_dir,
                    &leaf_wide,
                    leaf_byte_len,
                    NtOpenSpec {
                        desired_access: DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                        file_attributes: FILE_ATTRIBUTE_DIRECTORY,
                        share_access: FILE_SHARE_READ,
                        create_disposition: FILE_OPEN,
                        create_options: FILE_DIRECTORY_FILE
                            | FILE_OPEN_REPARSE_POINT
                            | FILE_SYNCHRONOUS_IO_NONALERT,
                        obj_attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
                    },
                )
                .map_err(ntstatus_to_io_error)?;
                let dir_info = handle_file_info(&leaf_dir)?;
                if (dir_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
                    || (dir_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "beneath leaf directory changed before removal",
                    ));
                }
                delete_handle_posix_or_legacy(&leaf_dir).map_err(ntstatus_to_io_error)?;
                drop(leaf_dir);
            } else if is_dir && is_reparse {
                leaf_was_dir_reparse = true;
            }
        }
        Err(STATUS_OBJECT_NAME_NOT_FOUND) => {}
        Err(status) => return Err(ntstatus_to_io_error(status)),
    }

    let pid = std::process::id();
    let mut staged_file: Option<fs::File> = None;
    for _ in 0..64 {
        let seq = WINDOWS_ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".libra-restore-tmp-{pid}-{seq}");
        let (tmp_wide, tmp_byte_len) = encode_nt_single_component(std::ffi::OsStr::new(&tmp_name))?;
        match nt_open_relative(
            &current_dir,
            &tmp_wide,
            tmp_byte_len,
            NtOpenSpec {
                desired_access: GENERIC_WRITE | DELETE | SYNCHRONIZE,
                file_attributes: FILE_ATTRIBUTE_NORMAL,
                share_access: FILE_SHARE_READ,
                create_disposition: FILE_CREATE,
                create_options: FILE_NON_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT,
                obj_attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            },
        ) {
            Ok(file) => {
                staged_file = Some(file);
                break;
            }
            Err(STATUS_OBJECT_NAME_COLLISION) => continue,
            Err(status) => return Err(ntstatus_to_io_error(status)),
        }
    }
    let mut guard = TempHandleGuard {
        file: staged_file.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted temporary filename attempts in pinned directory",
            )
        })?,
        published: false,
    };

    write_content(&mut guard.file)?;
    guard.file.flush()?;

    // A directory junction or directory symlink cannot be overwritten directly
    // by a regular-file rename on Windows; unlink only the reparse point itself
    // (never its target) right before publishing the fully written temp file.
    if leaf_was_dir_reparse {
        match nt_open_relative(
            &current_dir,
            &leaf_wide,
            leaf_byte_len,
            NtOpenSpec {
                desired_access: DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                file_attributes: 0,
                share_access: FILE_SHARE_READ,
                create_disposition: FILE_OPEN,
                create_options: FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                obj_attributes: OBJ_CASE_INSENSITIVE,
            },
        ) {
            Ok(reparse_handle) => {
                let rp_info = handle_file_info(&reparse_handle)?;
                if (rp_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    delete_handle_posix_or_legacy(&reparse_handle).map_err(ntstatus_to_io_error)?;
                }
                drop(reparse_handle);
            }
            Err(STATUS_OBJECT_NAME_NOT_FOUND) => {}
            Err(status) => return Err(ntstatus_to_io_error(status)),
        }
    }

    rename_handle_relative(&guard.file, &current_dir, &leaf_wide, leaf_byte_len)
        .map_err(ntstatus_to_io_error)?;
    guard.published = true;
    drop(guard);
    drop(current_dir);
    drop(pinned_ancestors);
    Ok(())
}

#[cfg(windows)]
fn open_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<fs::File> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;

    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let mut expected = root_path.clone();
    let mut last: Option<fs::File> = None;
    for component in rel.components() {
        let name = match component {
            Component::CurDir => continue,
            Component::Normal(name) => name,
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "beneath path must not contain '..' or a prefix",
                ));
            }
        };
        expected = expected.join(name);
        let file = open_windows_dir_nofollow(&expected)?;
        assert_final_path_matches(&file, &expected)?;
        if !path_is_beneath(
            &final_path_name(file.as_raw_handle() as HANDLE)?,
            &root_path,
        ) {
            return Err(io::Error::other(BeneathReparseOrEscapeError(
                "beneath open escaped the repository root",
            )));
        }
        last = Some(file);
    }
    last.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "beneath path had no component"))
}

#[cfg(windows)]
fn final_path_name(handle: windows_sys::Win32::Foundation::HANDLE) -> io::Result<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, VOLUME_NAME_DOS};
    let mut buf = vec![0u16; 1024];
    let len = unsafe {
        GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_DOS)
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    if (len as usize) >= buf.len() {
        buf.resize(len as usize + 1, 0);
        let len = unsafe {
            GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, VOLUME_NAME_DOS)
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(len as usize);
    } else {
        buf.truncate(len as usize);
    }
    use std::os::windows::ffi::OsStringExt;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buf)))
}

#[cfg(windows)]
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath path contains interior NUL",
        ));
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
fn path_is_beneath(candidate: &Path, root: &Path) -> bool {
    let candidate = crate::utils::util::strip_verbatim_prefix(candidate);
    let root = crate::utils::util::strip_verbatim_prefix(root);
    paths_equal_windows(&candidate, &root) || path_starts_with_windows(&candidate, &root)
}

#[cfg(windows)]
fn assert_handle_beneath(child: &fs::File, root_path: &Path) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    let child_path = final_path_name(child.as_raw_handle() as HANDLE)?;
    if !path_is_beneath(&child_path, root_path) {
        return Err(io::Error::other("beneath open escaped the repository root"));
    }
    Ok(())
}

#[cfg(windows)]
fn assert_final_path_matches(file: &fs::File, expected: &Path) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    let opened = final_path_name(file.as_raw_handle() as HANDLE)?;
    if !paths_equal_windows(
        &crate::utils::util::strip_verbatim_prefix(&opened),
        &crate::utils::util::strip_verbatim_prefix(expected),
    ) {
        return Err(io::Error::other(BeneathReparseOrEscapeError(
            "beneath open resolved to a different path than requested",
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn paths_equal_windows(left: &Path, right: &Path) -> bool {
    crate::utils::path_case::windows_ordinal_case_key(left.as_os_str())
        == crate::utils::path_case::windows_ordinal_case_key(right.as_os_str())
}

#[cfg(windows)]
fn path_starts_with_windows(candidate: &Path, root: &Path) -> bool {
    let candidate = crate::utils::path_case::windows_ordinal_case_key(candidate.as_os_str());
    let root = crate::utils::path_case::windows_ordinal_case_key(root.as_os_str());
    if candidate.len() <= root.len() || !candidate.starts_with(&root) {
        return false;
    }
    if root
        .last()
        .is_some_and(|unit| *unit == u16::from(b'\\') || *unit == u16::from(b'/'))
    {
        return true;
    }
    candidate
        .get(root.len())
        .is_some_and(|unit| *unit == u16::from(b'\\') || *unit == u16::from(b'/'))
}

fn nofollow_identity(root: &fs::File, rel: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        let stat = stat_nofollow(root, rel)?;
        Ok((stat.st_dev as u64, stat.st_ino as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;

        let parent = rel.parent().filter(|parent| !is_root_rel(parent));
        let name = rel.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "beneath identity missing file name",
            )
        })?;
        let dir = match parent {
            Some(parent) => open_beneath_platform(root, parent)?,
            None => dup_file(root)?,
        };
        let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
        let dir_path = final_path_name(dir.as_raw_handle() as HANDLE)?;
        let file = open_windows_nofollow(&dir_path.join(name), true, false, false)?;
        assert_handle_beneath(&file, &root_path)?;
        drop(dir);
        crate::utils::windows_fs::identity(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (root, rel);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "nofollow identity is unavailable on this platform",
        ))
    }
}

#[cfg(unix)]
fn stat_nofollow(root: &fs::File, rel: &Path) -> io::Result<libc::stat> {
    let parent = rel.parent().filter(|parent| !is_root_rel(parent));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath lstat missing file name",
        )
    })?;
    let dir = match parent {
        Some(parent) => open_beneath_platform(root, parent)?,
        None => dup_file(root)?,
    };
    fstatat_value(&dir, name)
}

#[cfg(unix)]
fn lstat_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<RawLstat> {
    let parent = rel.parent().filter(|p| !is_root_rel(p));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath lstat missing file name",
        )
    })?;
    let dir = match parent {
        Some(parent) => open_beneath_platform(root, parent)?,
        None => dup_file(root)?,
    };
    fstatat_raw(&dir, name)
}

#[cfg(windows)]
fn lstat_beneath_platform(root: &fs::File, rel: &Path) -> io::Result<RawLstat> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Foundation::HANDLE;
    let parent = rel.parent().filter(|p| !is_root_rel(p));
    let name = rel.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "beneath lstat missing file name",
        )
    })?;
    let dir = match parent {
        Some(parent) => open_beneath_platform(root, parent)?,
        None => dup_file(root)?,
    };
    let root_path = final_path_name(root.as_raw_handle() as HANDLE)?;
    let dir_path = final_path_name(dir.as_raw_handle() as HANDLE)?;
    let file = open_windows_nofollow(&dir_path.join(name), true, false, false)?;
    assert_handle_beneath(&file, &root_path)?;
    drop(dir);
    RawLstat::from_metadata(&file.metadata()?)
}

fn fstatat_nofollow(dir: &fs::File, name: &std::ffi::OsStr) -> io::Result<RawLstat> {
    #[cfg(unix)]
    {
        fstatat_raw(dir, name)
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::io::AsRawHandle;

        use windows_sys::Win32::Foundation::HANDLE;
        let dir_path = final_path_name(dir.as_raw_handle() as HANDLE)?;
        let file = open_windows_nofollow(&dir_path.join(name), true, false, false)?;
        assert_handle_beneath(&file, &dir_path)?;
        RawLstat::from_metadata(&file.metadata()?)
    }
}

#[cfg(unix)]
fn fstatat_raw(dir: &fs::File, name: &std::ffi::OsStr) -> io::Result<RawLstat> {
    fstatat_value(dir, name).map(|stat| RawLstat::from_libc_stat(&stat))
}

#[cfg(unix)]
fn fstatat_value(dir: &fs::File, name: &std::ffi::OsStr) -> io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let c_name = component_cstring(name)?;
    // SAFETY: libc::stat contains only integer fields on the supported Unix
    // targets; zero initialization produces a valid writable output buffer.
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: the borrowed directory descriptor and NUL-terminated name remain
    // live during the call; stat is an aligned, exclusively borrowed buffer.
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c_name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

/// Test harness seam: when `LIBRA_TEST=1` and the swap env vars are set,
/// force the matching relative open to fail closed with the same error the
/// real beneath path returns on escape. This is intentionally **non-mutating**
/// (no `remove_dir_all` / symlink injection in the shipped binary); real
/// check→open races are covered by unit tests that mutate only their tempdirs.
fn test_force_beneath_escape(rel: &Path) -> bool {
    if !cfg!(debug_assertions) {
        return false;
    }
    if std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_none() {
        return false;
    }
    let Ok(target) = std::env::var("LIBRA_TEST_BENEATH_TOCTOU_SWAP") else {
        return false;
    };
    if rel != Path::new(&target) && !rel.ends_with(&target) {
        return false;
    }
    // OUTSIDE must be set so callers cannot arm the seam by accident with a
    // single env var; the path itself is unused because the seam is
    // non-mutating.
    std::env::var_os("LIBRA_TEST_BENEATH_TOCTOU_OUTSIDE").is_some()
}

#[cfg(all(test, windows))]
fn create_windows_test_reparse(link: &Path, target: &Path) -> io::Result<()> {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status()?;
    if status.success() {
        return Ok(());
    }
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn managed_fuse_workspace_roots_do_not_enter_the_thread_cache() {
        let workspace = Path::new("/repo/.libra/worktree/fuse/topic/workspace");
        assert!(inside_managed_fuse_workspace(workspace));
        assert!(inside_managed_fuse_workspace(&workspace.join("subdir")));
        assert!(!inside_managed_fuse_workspace(Path::new(
            "/repo/.libra/worktree/fuse/topic/upper"
        )));
        assert!(!inside_managed_fuse_workspace(Path::new(
            "/repo/.libra/worktree/linked/topic"
        )));
    }

    #[cfg(windows)]
    #[test]
    fn clear_cached_root_releases_directory_delete_pin() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("cached-root");
        fs::create_dir(&root).expect("create root");
        fs::write(root.join("file.txt"), b"contents").expect("write file");

        drop(open_root(&root).expect("pin root"));
        fs::remove_dir_all(&root).expect_err("cache must deny deleting the pinned root");

        clear_cached_root();
        fs::remove_dir_all(&root).expect("cleared cache must allow deleting the root");
    }

    #[cfg(unix)]
    #[test]
    fn open_root_rejects_symlink() {
        let real = tempfile::tempdir().expect("real");
        let link_dir = tempfile::tempdir().expect("link parent");
        let link = link_dir.path().join("rootlink");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let error = open_root(&link).expect_err("symlinked root");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn open_root_invalidates_stale_cache_after_root_replace() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root_path = tmp.path().join("wt");
        fs::create_dir(&root_path).unwrap();
        fs::write(root_path.join("old.txt"), b"old\n").unwrap();
        let first = open_root(&root_path).expect("first open");
        let first_names: Vec<_> = read_dir_fd(first)
            .expect("list first")
            .map(|entry| entry.expect("dirent").name)
            .collect();
        assert!(first_names.iter().any(|n| n == "old.txt"));

        let retired = tmp.path().join("retired");
        fs::rename(&root_path, &retired).unwrap();
        fs::create_dir(&root_path).unwrap();
        fs::write(root_path.join("new.txt"), b"new\n").unwrap();

        let second = open_root(&root_path).expect("reopen after replace");
        let second_names: Vec<_> = read_dir_fd(second)
            .expect("list second")
            .map(|entry| entry.expect("dirent").name)
            .collect();
        assert!(second_names.iter().any(|n| n == "new.txt"));
        assert!(!second_names.iter().any(|n| n == "old.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn open_beneath_rejects_escaping_symlink() {
        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("decoy.txt"), b"secret\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root_dir.path().join("link")).unwrap();
        let root = open_root(root_dir.path()).expect("open root");
        let error = open_beneath(&root, Path::new("link")).expect_err("symlink must fail");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn open_beneath_accepts_real_subdirectory() {
        let root_dir = tempfile::tempdir().expect("root");
        fs::create_dir(root_dir.path().join("inner")).unwrap();
        fs::write(root_dir.path().join("inner/a.txt"), b"ok\n").unwrap();
        let root = open_root(root_dir.path()).expect("open root");
        let dir = open_beneath(&root, Path::new("inner")).expect("real dir");
        let listing = read_dir_fd(dir).expect("fdopendir");
        let names: Vec<_> = listing.map(|entry| entry.expect("dirent").name).collect();
        assert!(names.iter().any(|n| n == "a.txt"));
    }

    /// Cached `open_root` returns `dup` of one open-file description. A first
    /// `read_dir_fd` that drains the directory must not make the next listing
    /// through the same cache appear empty.
    #[cfg(unix)]
    #[test]
    fn read_dir_fd_rewinds_shared_cached_root_offset() {
        let root_dir = tempfile::tempdir().expect("root");
        fs::write(root_dir.path().join("visible.txt"), b"ok\n").unwrap();
        let first = open_beneath(&open_root(root_dir.path()).expect("root"), Path::new(""))
            .and_then(read_dir_fd)
            .expect("first listing");
        let first_names: Vec<_> = first.map(|entry| entry.expect("dirent").name).collect();
        assert!(
            first_names.iter().any(|n| n == "visible.txt"),
            "first listing sees the file: {first_names:?}"
        );
        let second = open_beneath(&open_root(root_dir.path()).expect("root"), Path::new(""))
            .and_then(read_dir_fd)
            .expect("second listing");
        let second_names: Vec<_> = second.map(|entry| entry.expect("dirent").name).collect();
        assert!(
            second_names.iter().any(|n| n == "visible.txt"),
            "second listing must rewind the shared cached offset: {second_names:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn open_beneath_rejects_directory_swapped_for_escape() {
        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("decoy.txt"), b"secret\n").unwrap();
        fs::create_dir(root_dir.path().join("swapme")).unwrap();
        fs::write(root_dir.path().join("swapme/inside.txt"), b"ok\n").unwrap();
        let root = open_root(root_dir.path()).expect("open root");
        open_beneath(&root, Path::new("swapme")).expect("pre-swap dir");
        fs::remove_dir_all(root_dir.path().join("swapme")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root_dir.path().join("swapme")).unwrap();
        let error = open_beneath(&root, Path::new("swapme")).expect_err("swapped symlink");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn lstat_beneath_sees_symlink_leaf_without_following() {
        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("decoy.txt"), b"secret\n").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("decoy.txt"),
            root_dir.path().join("leaf"),
        )
        .unwrap();
        let root = open_root(root_dir.path()).expect("open root");
        let stat = lstat_beneath(&root, Path::new("leaf")).expect("lstat leaf");
        assert!(stat.is_symlink);
        assert!(!stat.is_dir);
        assert!(!stat.is_file);
    }

    #[cfg(windows)]
    #[test]
    fn open_beneath_rejects_directory_junction() {
        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("decoy.txt"), b"secret\n").unwrap();
        let link = root_dir.path().join("link");
        create_windows_test_reparse(&link, outside.path()).expect("junction");
        let root = open_root(root_dir.path()).expect("open root");
        let error = open_beneath(&root, Path::new("link")).expect_err("junction must fail");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(windows)]
    #[test]
    fn open_beneath_rejects_directory_swapped_for_junction() {
        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("decoy.txt"), b"secret\n").unwrap();
        fs::create_dir(root_dir.path().join("swapme")).unwrap();
        fs::write(root_dir.path().join("swapme/inside.txt"), b"ok\n").unwrap();
        let root = open_root(root_dir.path()).expect("open root");
        open_beneath(&root, Path::new("swapme")).expect("pre-swap dir");
        fs::remove_dir_all(root_dir.path().join("swapme")).unwrap();
        create_windows_test_reparse(&root_dir.path().join("swapme"), outside.path())
            .expect("junction");
        let error = open_beneath(&root, Path::new("swapme")).expect_err("swapped junction");
        assert_ne!(error.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(windows)]
    #[test]
    fn write_regular_file_atomic_beneath_stays_pinned_after_root_rename_and_junction_swap() {
        let container = tempfile::tempdir().expect("container");
        let workdir = container.path().join("worktree");
        let renamed_workdir = container.path().join("worktree-renamed");
        let outside = container.path().join("outside");
        fs::create_dir(&workdir).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("root-file.txt"), b"outside-root\n").unwrap();

        let root = open_root(&workdir).expect("open root");

        // `open_root` intentionally omits FILE_SHARE_DELETE on Windows, so the
        // pinned root cannot be renamed away or replaced with a junction while
        // the handle is held. This test originally exercised the handle-relative
        // writer while delete sharing was allowed; assert the stronger pin
        // directly and keep the writer coverage below.
        let rename_error = fs::rename(&workdir, &renamed_workdir)
            .expect_err("pinned Windows root must reject rename with ERROR_SHARING_VIOLATION");
        assert_eq!(
            rename_error.raw_os_error(),
            Some(32),
            "expected ERROR_SHARING_VIOLATION (32) while root is pinned: {rename_error:?}"
        );
        assert!(!renamed_workdir.exists());

        // Writing at the root itself must land in the pinned `workdir`, never `outside`.
        write_regular_file_atomic_beneath_windows(
            &root,
            &[],
            std::ffi::OsStr::new("root-file.txt"),
            b"inside-root\n",
        )
        .expect("handle-relative root write");
        assert_eq!(
            fs::read(workdir.join("root-file.txt")).unwrap(),
            b"inside-root\n"
        );
        assert_eq!(
            fs::read(outside.join("root-file.txt")).unwrap(),
            b"outside-root\n"
        );

        // Creating nested parent directories and writing a nested file must also
        // stay strictly inside the pinned `workdir`, never `outside`.
        write_regular_file_atomic_beneath_windows(
            &root,
            &[
                std::ffi::OsString::from("nested"),
                std::ffi::OsString::from("sub"),
            ],
            std::ffi::OsStr::new("leaf.txt"),
            b"inside-nested\n",
        )
        .expect("handle-relative nested write");
        assert_eq!(
            fs::read(workdir.join("nested").join("sub").join("leaf.txt")).unwrap(),
            b"inside-nested\n"
        );
        assert!(!outside.join("nested").exists());

        // A junction parent inside the original worktree must fail closed.
        create_windows_test_reparse(&workdir.join("link-parent"), &outside)
            .expect("create junction parent");
        let err = write_regular_file_atomic_beneath_windows(
            &root,
            &[std::ffi::OsString::from("link-parent")],
            std::ffi::OsStr::new("root-file.txt"),
            b"escaped\n",
        )
        .expect_err("junction parent must be rejected");
        assert!(is_beneath_reparse_or_escape_error(&err), "err={err:?}");
        assert_eq!(
            fs::read(outside.join("root-file.txt")).unwrap(),
            b"outside-root\n"
        );

        // A non-empty leaf directory must return DirectoryNotEmpty, while an
        // empty leaf directory is replaced cleanly.
        let nonempty = workdir.join("nonempty");
        fs::create_dir(&nonempty).unwrap();
        fs::write(nonempty.join("keep.txt"), b"keep\n").unwrap();
        let dir_err = write_regular_file_atomic_beneath_windows(
            &root,
            &[],
            std::ffi::OsStr::new("nonempty"),
            b"replace\n",
        )
        .expect_err("non-empty directory must fail");
        assert_eq!(dir_err.kind(), io::ErrorKind::DirectoryNotEmpty);

        let empty_dir = workdir.join("empty-dir");
        fs::create_dir(&empty_dir).unwrap();
        write_regular_file_atomic_beneath_windows(
            &root,
            &[],
            std::ffi::OsStr::new("empty-dir"),
            b"now-a-file\n",
        )
        .expect("empty dir should be replaced");
        assert_eq!(fs::read(&empty_dir).unwrap(), b"now-a-file\n");

        drop(root);
        clear_cached_root();
    }

    #[cfg(unix)]
    #[test]
    fn write_regular_file_atomic_beneath_rejects_symlink_parent_and_leaf() {
        use std::os::unix::fs::PermissionsExt;

        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("victim.txt"), b"original\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root_dir.path().join("link_dir")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("victim.txt"),
            root_dir.path().join("link_file"),
        )
        .unwrap();

        let root = open_root(root_dir.path()).expect("open root");

        // Nested regular file creation with explicit mode succeeds.
        write_regular_file_atomic_beneath(
            &root,
            Path::new("nested/sub/app.sh"),
            b"#!/bin/sh\n",
            Some(0o755),
        )
        .expect("nested atomic write");
        assert_eq!(
            fs::read(root_dir.path().join("nested/sub/app.sh")).unwrap(),
            b"#!/bin/sh\n"
        );
        let mode = fs::symlink_metadata(root_dir.path().join("nested/sub/app.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);

        // Symlink ancestor must be rejected without touching outside.
        let err = write_regular_file_atomic_beneath(
            &root,
            Path::new("link_dir/victim.txt"),
            b"pwned\n",
            Some(0o644),
        )
        .expect_err("symlink ancestor must fail");
        assert_ne!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            fs::read(outside.path().join("victim.txt")).unwrap(),
            b"original\n"
        );

        // Symlink leaf must be rejected without modifying target.
        let err = write_regular_file_atomic_beneath(
            &root,
            Path::new("link_file"),
            b"pwned\n",
            Some(0o644),
        )
        .expect_err("symlink leaf must fail");
        assert!(is_beneath_reparse_or_escape_error(&err), "err={err:?}");
        assert_eq!(
            fs::read(outside.path().join("victim.txt")).unwrap(),
            b"original\n"
        );
    }

    #[cfg(windows)]
    #[test]
    fn create_symlink_beneath_materializes_link_target_as_regular_file() {
        let root_dir = tempfile::tempdir().expect("root");
        let root = open_root(root_dir.path()).expect("open root");

        create_symlink_beneath(&root, Path::new("dir/link.txt"), b"../target with space")
            .expect("materialize link target");

        let path = root_dir.path().join("dir/link.txt");
        let metadata = fs::symlink_metadata(&path).expect("link metadata");
        assert!(metadata.is_file());
        assert!(!metadata.file_type().is_symlink());
        assert_eq!(
            fs::read(&path).expect("read target bytes"),
            b"../target with space"
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_symlink_and_chmod_beneath_refuse_symlink_ancestors() {
        use std::os::unix::fs::PermissionsExt;

        let root_dir = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let outside_file = outside.path().join("victim.txt");
        fs::write(&outside_file, b"keep\n").unwrap();
        fs::set_permissions(&outside_file, fs::Permissions::from_mode(0o644)).unwrap();

        std::os::unix::fs::symlink(outside.path(), root_dir.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(&outside_file, root_dir.path().join("leaf_link")).unwrap();
        fs::write(root_dir.path().join("real.sh"), b"echo hi\n").unwrap();
        fs::set_permissions(
            root_dir.path().join("real.sh"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        let root = open_root(root_dir.path()).expect("open root");

        // Creating a nested symlink succeeds and records exact target.
        create_symlink_beneath(&root, Path::new("dir/nested/link"), b"../target.txt")
            .expect("create nested symlink");
        assert_eq!(
            fs::read_link(root_dir.path().join("dir/nested/link")).unwrap(),
            Path::new("../target.txt")
        );

        // Creating a symlink through a symlink parent must fail closed.
        create_symlink_beneath(&root, Path::new("escape/evil_link"), b"target")
            .expect_err("symlink parent must reject symlink creation");
        assert!(!outside.path().join("evil_link").exists());

        // chmod on a real file updates its mode.
        chmod_regular_file_beneath(&root, Path::new("real.sh"), 0o755).expect("chmod real.sh");
        assert_eq!(
            fs::symlink_metadata(root_dir.path().join("real.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // chmod through a symlink parent or on a symlink leaf must fail closed.
        chmod_regular_file_beneath(&root, Path::new("escape/victim.txt"), 0o777)
            .expect_err("chmod through symlink parent must fail");
        chmod_regular_file_beneath(&root, Path::new("leaf_link"), 0o777)
            .expect_err("chmod on symlink leaf must fail");
        assert_eq!(
            fs::symlink_metadata(&outside_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_file_beneath_rejects_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};

        let root_dir = tempfile::tempdir().expect("root");
        let fifo_path = root_dir.path().join("pipe");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).expect("cstr");
        // SAFETY: `c_fifo` is a valid NUL-terminated path in our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let root = open_root(root_dir.path()).expect("open root");
        let err = read_file_beneath(&root, Path::new("pipe"))
            .expect_err("FIFO must be rejected immediately without blocking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let err = read_file_beneath_bounded(&root, Path::new("pipe"), 1024)
            .expect_err("bounded read on FIFO must fail immediately without blocking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_file_beneath_bounded_enforces_size_limit() {
        let root_dir = tempfile::tempdir().expect("root");
        let payload = vec![b'a'; 256];
        fs::write(root_dir.path().join("data.bin"), &payload).expect("write");

        let root = open_root(root_dir.path()).expect("open root");
        let exact = read_file_beneath_bounded(&root, Path::new("data.bin"), 256)
            .expect("exact limit should succeed");
        assert_eq!(exact, payload);

        let err = read_file_beneath_bounded(&root, Path::new("data.bin"), 255)
            .expect_err("file larger than limit must fail closed");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum allowed"));
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dir_beneath_only_chmods_newly_created_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root_dir = tempfile::tempdir().expect("root");
        let existing = root_dir.path().join("existing");
        fs::create_dir(&existing).expect("create existing");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o700)).expect("chmod 700");

        let root = open_root(root_dir.path()).expect("open root");

        // Pre-existing directory must NEVER have its permissions widened.
        ensure_dir_beneath(&root, Path::new("existing"), Some(0o755))
            .expect("existing directory succeeds without chmod");
        assert_eq!(
            fs::symlink_metadata(&existing)
                .expect("stat existing")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        // Newly created directory receives the requested restrictive mode atomically.
        ensure_dir_beneath(&root, Path::new("nested/fresh"), Some(0o700))
            .expect("create nested fresh directory");
        assert_eq!(
            fs::symlink_metadata(root_dir.path().join("nested/fresh"))
                .expect("stat fresh")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[cfg(windows)]
    #[test]
    fn clear_cached_root_releases_pin_cached_on_another_thread() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().join("cached-root");
        fs::create_dir(&root).expect("create root");

        let (pinned_tx, pinned_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker_root = root.clone();
        let worker = std::thread::spawn(move || {
            drop(open_root(&worker_root).expect("pin root"));
            pinned_tx.send(()).expect("signal pinned root");
            release_rx.recv().expect("wait for release");
        });

        pinned_rx.recv().expect("wait for pinned root");
        fs::remove_dir(&root).expect_err("cache must deny deleting the pinned root");
        clear_cached_root();
        fs::remove_dir(&root).expect("cleared cache must allow deleting the root");

        release_tx.send(()).expect("release worker");
        worker.join().expect("join worker");
    }

    #[cfg(windows)]
    fn clear_thread_cached_root() {
        CACHED_ROOT.with(|slot| {
            slot.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        });
    }

    #[cfg(windows)]
    fn long_beneath_test_directory(root: &Path, minimum_units: usize) -> PathBuf {
        use std::os::windows::ffi::OsStrExt;

        let mut directory = root.to_path_buf();
        while directory.as_os_str().encode_wide().count() < minimum_units {
            directory.push("beneath-long-path-segment");
        }
        fs::create_dir_all(&directory).expect("create long beneath directory");
        directory
    }

    #[cfg(windows)]
    #[test]
    fn windows_open_beneath_matches_non_ascii_case_alias() {
        let root_dir = tempfile::tempdir().expect("root");
        let cafe = root_dir.path().join("Café");
        fs::create_dir(&cafe).expect("create Café directory");
        fs::write(cafe.join("inside.txt"), b"non-ascii case ok").expect("write inner file");

        let root = open_root(root_dir.path()).expect("open root");
        let directory = open_beneath(&root, Path::new("CAFÉ"))
            .expect("non-ASCII case alias must resolve beneath the root");
        drop(directory);

        let mut file = open_file_beneath_nonblocking(&root, Path::new("CAFÉ/inside.txt"))
            .expect("non-ASCII case alias file must open beneath the root");
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut contents).expect("read aliased inner file");
        assert_eq!(contents, b"non-ascii case ok");
        clear_thread_cached_root();
    }

    #[cfg(windows)]
    #[test]
    fn windows_same_nofollow_entry_accepts_reparse_leaf_entries() {
        let tmp = tempfile::tempdir().expect("tmp");
        let target = tmp.path().join("target-dir");
        fs::create_dir(&target).expect("create junction target");
        let junction = tmp.path().join("junction");
        create_windows_test_reparse(&junction, &target).expect("create junction");
        let root = open_root(tmp.path()).expect("open root");

        assert!(
            same_nofollow_entry(&root, Path::new("junction"), Path::new("junction"))
                .expect("junction leaf identity must be readable without following")
        );
        assert!(
            !same_nofollow_entry(&root, Path::new("junction"), Path::new("target-dir"))
                .expect("junction identity must differ from its target")
        );

        let file_target = tmp.path().join("target.txt");
        fs::write(&file_target, b"content").expect("write symlink target");
        let file_link = tmp.path().join("file-link");
        match std::os::windows::fs::symlink_file(&file_target, &file_link) {
            Ok(()) => assert!(
                same_nofollow_entry(&root, Path::new("file-link"), Path::new("file-link"))
                    .expect("symlink leaf identity must be readable without following")
            ),
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) => {}
            Err(error) => panic!("create file symlink: {error}"),
        }
        clear_thread_cached_root();
    }

    #[cfg(windows)]
    #[test]
    fn windows_open_root_and_file_beneath_beyond_max_path() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root_dir = long_beneath_test_directory(tmp.path(), 260);
        fs::write(root_dir.join("inside.txt"), b"long path ok").expect("write long-path file");

        let root = open_root(&root_dir).expect("open root beyond MAX_PATH");
        let mut file = open_file_beneath_nonblocking(&root, Path::new("inside.txt"))
            .expect("open file beneath root beyond MAX_PATH");
        let mut contents = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut contents).expect("read long-path file");
        assert_eq!(contents, b"long path ok");

        let reopened = open_root(&root_dir).expect("revalidate cached root beyond MAX_PATH");
        drop(reopened);
        clear_thread_cached_root();
    }
}
