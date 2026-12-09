//! Shared repository permissions helper aligning with Git's `path.c:calc_shared_perm`.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{LazyLock, RwLock},
};

static REPO_SHARED_CACHE: LazyLock<RwLock<HashMap<PathBuf, Option<SharedMode>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

#[cfg(debug_assertions)]
fn shared_perm_failpoint_active(target: &str) -> bool {
    std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_TEST_SHARED_PERM_FAIL")
            .ok()
            .as_deref()
            .map(str::trim)
            == Some(target)
}

#[cfg(not(debug_assertions))]
fn shared_perm_failpoint_active(_target: &str) -> bool {
    false
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SharedModeError {
    #[error("invalid shared mode '{0}': file owner must have read and write permissions")]
    OwnerPermissionsMissing(String),
    #[error("invalid shared mode '{0}'")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedMode {
    Umask,
    Group,
    All,
    Numeric { raw: String, bits: u32 },
}

impl SharedMode {
    pub fn parse(raw: &str) -> Result<Self, SharedModeError> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "umask" | "false" | "no" | "off" | "0" => Ok(Self::Umask),
            "group" | "true" | "yes" | "on" | "1" => Ok(Self::Group),
            "all" | "world" | "everybody" | "2" => Ok(Self::All),
            _ => {
                if let Ok(val) = u32::from_str_radix(trimmed, 8) {
                    if val == 0 {
                        return Ok(Self::Umask);
                    }
                    if val == 1 {
                        return Ok(Self::Group);
                    }
                    if val == 2 {
                        return Ok(Self::All);
                    }
                    if val & 0o600 != 0o600 {
                        return Err(SharedModeError::OwnerPermissionsMissing(raw.to_string()));
                    }
                    let bits = val & 0o666;
                    return Ok(Self::Numeric {
                        raw: format!("0{bits:o}"),
                        bits,
                    });
                }
                Err(SharedModeError::Invalid(raw.to_string()))
            }
        }
    }

    pub fn config_value(&self) -> &str {
        match self {
            Self::Umask => "0",
            Self::Group => "1",
            Self::All => "2",
            Self::Numeric { raw, .. } => raw.as_str(),
        }
    }

    pub fn should_persist(&self) -> bool {
        !matches!(self, Self::Umask)
    }

    #[cfg(not(target_os = "windows"))]
    pub fn permission_bits(&self) -> Option<u32> {
        match self {
            Self::Umask => None,
            Self::Group => Some(0o2775),
            Self::All => Some(0o2777),
            Self::Numeric { bits, .. } => Some(*bits),
        }
    }
}

/// Ascend from `path` to find the repository storage root (`.libra` or bare root).
pub fn find_storage_root(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() { path } else { path.parent()? };
    for ancestor in start.ancestors() {
        if ancestor.file_name() == Some(std::ffi::OsStr::new(".libra")) && ancestor.is_dir() {
            return Some(ancestor.to_path_buf());
        }
        if ancestor.join("libra.db").is_file()
            || ancestor
                .join(crate::storage::manifest::STORAGE_FORMAT_MANIFEST_FILE)
                .is_file()
        {
            return Some(ancestor.to_path_buf());
        }
        let dot_libra = ancestor.join(".libra");
        if dot_libra.join("libra.db").is_file()
            || dot_libra
                .join(crate::storage::manifest::STORAGE_FORMAT_MANIFEST_FILE)
                .is_file()
        {
            return Some(dot_libra);
        }
    }
    None
}

/// Enforce the `config-read` (or direct `repo-config-read`) test failpoint if active.
pub(crate) fn check_config_read_failpoint(path: &Path) -> io::Result<()> {
    if shared_perm_failpoint_active("config-read") {
        return Err(io::Error::other(format!(
            "failed to read core.sharedRepository for '{}': LIBRA_TEST_SHARED_PERM_FAIL=config-read failpoint",
            path.display()
        )));
    }
    Ok(())
}

fn check_direct_repo_config_read_failpoint(path: &Path) -> io::Result<()> {
    if shared_perm_failpoint_active("repo-config-read") {
        return Err(io::Error::other(format!(
            "failed to read core.sharedRepository for '{}': LIBRA_TEST_SHARED_PERM_FAIL=repo-config-read failpoint",
            path.display()
        )));
    }
    Ok(())
}

/// Look up a cached repository shared mode without opening a database connection.
///
/// Returns `Ok(Some(mode))` on a cache hit and `Ok(None)` on a cache miss.
pub(crate) fn get_cached_repo_shared_mode(
    storage_root: &Path,
) -> io::Result<Option<Option<SharedMode>>> {
    let cache = REPO_SHARED_CACHE
        .read()
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(cache.get(storage_root).cloned())
}

fn get_repo_shared_mode_inner(
    storage_root: &Path,
    direct_repo_call: bool,
) -> io::Result<Option<SharedMode>> {
    check_config_read_failpoint(storage_root)?;
    if direct_repo_call {
        check_direct_repo_config_read_failpoint(storage_root)?;
    }
    if let Some(mode) = get_cached_repo_shared_mode(storage_root)? {
        return Ok(mode);
    }

    let mode = read_repo_shared_mode_uncached(storage_root)?;
    let mut cache = REPO_SHARED_CACHE
        .write()
        .map_err(|e| io::Error::other(e.to_string()))?;
    cache.insert(storage_root.to_path_buf(), mode.clone());
    Ok(mode)
}

/// Retrieve the cached repository shared mode, or query and cache it once.
pub fn get_repo_shared_mode(storage_root: &Path) -> io::Result<Option<SharedMode>> {
    get_repo_shared_mode_inner(storage_root, true)
}

fn read_shared_mode_sqlite_inline(db_path: &Path) -> io::Result<Option<String>> {
    match db_path.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => return Err(e),
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| io::Error::other(e.to_string()))?;
    rt.block_on(async move {
        use sea_orm::{ConnectionTrait, Statement};

        // Permission reads must never migrate the schema: use a raw
        // connection and read only the one key, tried in both spellings.
        let conn = crate::internal::db::open_database_without_migrations(db_path)
            .await
            .map_err(|e| {
                io::Error::other(format!(
                    "failed to open '{}' while reading core.sharedRepository: {e}",
                    db_path.display()
                ))
            })?;
        // Minimal fixtures and legacy pre-config_kv SQLite databases do not
        // carry a `config_kv` table; treat true absence as unconfigured
        // while failing closed on unexpected schema objects (e.g. a view) or
        // SQL/corruption/busy failures.
        let schema_row = conn
            .query_one_raw(Statement::from_string(
                conn.get_database_backend(),
                "SELECT type AS obj_type FROM sqlite_master WHERE lower(name) = 'config_kv' AND type != 'trigger' LIMIT 1"
                    .to_owned(),
            ))
            .await
            .map_err(|e| {
                io::Error::other(format!(
                    "failed to inspect schema of '{}' while reading core.sharedRepository: {e}",
                    db_path.display()
                ))
            })?;
        let Some(schema_row) = schema_row else {
            let _ = conn.close().await;
            return Ok::<Option<String>, io::Error>(None);
        };
        let obj_type: String = schema_row.try_get_by("obj_type").map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "failed to decode sqlite_master type for 'config_kv' in '{}': {e}",
                    db_path.display()
                ),
            )
        })?;
        if obj_type != "table" {
            let _ = conn.close().await;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unexpected sqlite schema object type '{obj_type}' for 'config_kv' in '{}'",
                    db_path.display()
                ),
            ));
        }
        let mut value = None;
        for key in ["core.sharedRepository", "core.sharedrepository"] {
            match crate::internal::config::ConfigKv::get_with_conn(&conn, key).await {
                Ok(Some(entry)) => {
                    value = Some(entry.value);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    let _ = conn.close().await;
                    return Err(io::Error::other(format!(
                        "failed to read {key} from '{}': {e}",
                        db_path.display()
                    )));
                }
            }
        }
        let _ = conn.close().await;
        Ok::<Option<String>, io::Error>(value)
    })
}

#[cfg(feature = "storage-redb")]
fn read_shared_mode_redb_inline(git_db_path: &Path) -> io::Result<Option<String>> {
    match git_db_path.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(e) => return Err(e),
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| io::Error::other(e.to_string()))?;
    rt.block_on(async move {
        let store = crate::storage::RedbConfigStore::open_read_only(
            git_db_path,
            crate::internal::db::schema::DatabaseRole::Repository,
        )
        .map_err(|e| {
            io::Error::other(format!(
                "failed to open '{}' while reading core.sharedRepository: {e}",
                git_db_path.display()
            ))
        })?;
        let mut value = None;
        for key in ["core.sharedRepository", "core.sharedrepository"] {
            match crate::internal::config::ConfigKv::get_with_store(&store, key).await {
                Ok(Some(entry)) => {
                    value = Some(entry.value);
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(io::Error::other(format!(
                        "failed to read {key} from '{}': {e}",
                        git_db_path.display()
                    )));
                }
            }
        }
        Ok::<Option<String>, io::Error>(value)
    })
}

fn read_repo_shared_mode_uncached_inline(storage_root: &Path) -> io::Result<Option<SharedMode>> {
    use crate::storage::{
        backend::StorageBackendKind,
        manifest::{StorageAuthority, detect_storage_authority},
    };

    let authority =
        detect_storage_authority(storage_root).map_err(|e| io::Error::other(e.to_string()))?;

    let res = match authority {
        StorageAuthority::FreshEmpty => return Ok(None),
        StorageAuthority::Manifest(layout) if layout.backend == StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                read_shared_mode_redb_inline(&layout.git_db_path)?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = layout;
                return Ok(None);
            }
        }
        StorageAuthority::Manifest(layout) => read_shared_mode_sqlite_inline(&layout.git_db_path)?,
        StorageAuthority::LegacySqlite { git_db_path } => {
            read_shared_mode_sqlite_inline(&git_db_path)?
        }
    };

    match res {
        Some(raw) => {
            let mode = SharedMode::parse(&raw)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
            Ok(Some(mode))
        }
        None => Ok(None),
    }
}

fn read_repo_shared_mode_uncached(storage_root: &Path) -> io::Result<Option<SharedMode>> {
    let root_owned = storage_root.to_path_buf();
    std::thread::spawn(move || read_repo_shared_mode_uncached_inline(&root_owned))
        .join()
        .map_err(|_| io::Error::other("thread panicked reading sharedRepository"))?
}

/// Get the shared mode for the repository containing `path`, or `None` if outside a repo.
pub fn get_shared_mode_for_path(path: &Path) -> io::Result<Option<SharedMode>> {
    if let Some(root) = find_storage_root(path) {
        get_repo_shared_mode_inner(&root, false)
    } else {
        Ok(None)
    }
}

/// Async, deadline-bounded counterpart to [`get_shared_mode_for_path`] for
/// non-blocking lock acquisition (`MaintenanceLock::shared_until`).
///
/// Returns:
/// - `Ok(None)` if `deadline` elapsed before database lookup completed;
/// - `Ok(Some(mode))` if the repository shared mode resolved in time;
/// - `Err(e)` if lookup failed within the budget.
#[cfg_attr(
    not(all(test, feature = "test-live-agent")),
    allow(
        dead_code,
        reason = "only MaintenanceLock::shared_until consumes this helper"
    )
)]
pub(crate) async fn get_shared_mode_for_path_until(
    path: &Path,
    deadline: std::time::Instant,
) -> io::Result<Option<Option<SharedMode>>> {
    if std::time::Instant::now() >= deadline {
        return Ok(None);
    }
    let Some(root) = find_storage_root(path) else {
        return Ok(Some(None));
    };
    check_config_read_failpoint(&root)?;
    if let Some(mode) = get_cached_repo_shared_mode(&root)? {
        return Ok(Some(mode));
    }

    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Ok(None);
    }

    // Use a detached OS thread + oneshot rather than `tokio::task::spawn_blocking`
    // so an immediate caller timeout does not stall `Runtime::drop()` behind a
    // SQLite busy-timeout wait.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread_root = root.clone();
    std::thread::spawn(move || {
        let res = read_repo_shared_mode_uncached_inline(&thread_root);
        if let Ok(mode) = &res
            && let Ok(mut cache) = REPO_SHARED_CACHE.write()
        {
            cache.insert(thread_root, mode.clone());
        }
        let _ = tx.send(res);
    });

    match tokio::time::timeout(remaining, rx).await {
        Ok(Ok(Ok(mode))) => Ok(Some(mode)),
        Ok(Ok(Err(err))) => Err(err),
        Ok(Err(_)) => Err(io::Error::other("thread panicked reading sharedRepository")),
        Err(_) => Ok(None),
    }
}

/// Set a cached repository shared mode (used by init and testing).
pub fn set_cached_repo_shared_mode(storage_root: PathBuf, mode: Option<SharedMode>) {
    if let Ok(mut cache) = REPO_SHARED_CACHE.write() {
        cache.insert(storage_root, mode);
    }
}

/// Clear the repository shared mode cache (used by tests).
pub fn clear_cached_repo_shared_mode(storage_root: Option<&Path>) {
    if let Ok(mut cache) = REPO_SHARED_CACHE.write() {
        if let Some(root) = storage_root {
            cache.remove(root);
        } else {
            cache.clear();
        }
    }
}

/// Calculate the resulting file or directory mode for `mode` given `shared`.
///
/// Follows Git's `calc_shared_perm` in `path.c`:
/// - When `shared` is `Umask`, returns `mode` unchanged.
/// - For non-numeric shared modes:
///   - Group: overlay `0660` (or `0664` for everybody / All)
///   - If owner cannot write, strip group write (`!(mode & 0200) -> mode &= ~0020`).
///   - If owner can execute, copy read bits to execute bits (`mode |= (mode & 0444) >> 2`).
/// - For numeric modes: replace lower 9 bits (`mode &= !0777; mode |= (bits & 0777);`).
/// - For directories:
///   - Copy read bits to execute bits (`mode |= (mode & 0444) >> 2`).
///   - If `Group`, `All`, or numeric mode with group read/write (`bits & 0060 != 0`), add setgid (`02000`).
pub fn calc_shared_perm(mode: u32, is_dir: bool, shared: &SharedMode) -> u32 {
    let mut perm = mode;

    match shared {
        SharedMode::Umask => return mode,
        // Git's PERM_GROUP adds 0660 and PERM_EVERYBODY adds 0664; the
        // result already carries the group/other read bits, so no further
        // execute-bit propagation is needed.
        SharedMode::Group => perm |= 0o660,
        SharedMode::All => perm |= 0o664,
        SharedMode::Numeric { bits, .. } => {
            let was_executable = (mode & 0o100) != 0;
            perm = (perm & !0o777) | (bits & 0o777);
            if was_executable {
                perm |= (perm & 0o444) >> 2;
            }
        }
    }

    if is_dir {
        perm |= (perm & 0o444) >> 2;
        let has_group = match shared {
            SharedMode::Group | SharedMode::All => true,
            SharedMode::Numeric { bits, .. } => (bits & 0o060) != 0,
            SharedMode::Umask => false,
        };
        if has_group {
            perm |= 0o2000;
        }
    }

    perm
}

/// Calculate the permissions for a loose object or pack/index file.
///
/// Follows Git's read-only object file semantics:
/// - Group and All get 0444
/// - Numeric modes retain group read if bit 0040 is set, and other read if bit 0004 is set
pub fn calc_shared_object_perm(shared: &SharedMode) -> u32 {
    match shared {
        SharedMode::Umask => 0o444,
        SharedMode::Group | SharedMode::All => 0o444,
        SharedMode::Numeric { bits, .. } => {
            let mut mode = 0o444;
            if (bits & 0o040) == 0 {
                mode &= !0o040;
            }
            if (bits & 0o004) == 0 {
                mode &= !0o004;
            }
            mode
        }
    }
}

/// Returns true if `path` is an allowlisted owner-only file that must NEVER be widened.
pub fn is_owner_only_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    matches!(
        name,
        "vault.db" | "vault.db-wal" | "vault.db-shm" | "vault.db-journal"
    ) || name.starts_with(".vault")
        || name.starts_with("credentials")
        || name.starts_with("auth")
}

#[cfg(unix)]
fn is_nofollow_symlink_error(err: &io::Error) -> bool {
    match err.raw_os_error() {
        Some(libc::ELOOP) => true,
        #[cfg(target_os = "freebsd")]
        Some(libc::EMLINK) => true,
        #[cfg(target_os = "netbsd")]
        Some(libc::EFTYPE) => true,
        _ => false,
    }
}

/// Open `path` through descriptor-pinned parent traversal without following
/// symlinks on any component or the final entry.
///
/// Returns `Ok(None)` when the final path component is a symlink (`O_NOFOLLOW`
/// reports `ELOOP` or platform equivalent) so callers can skip symlinks without
/// ever issuing a path-based `chmod`. `O_NONBLOCK` ensures opening a FIFO never
/// stalls.
#[cfg(unix)]
/// Descriptor-pinned `chmod` that never follows symlinks and can still repair
/// owned files whose current mode denies read permission (e.g. `0o000`).
///
/// - When `skip_symlinks` is `true`, a final symlink component returns `Ok(())`
///   without touching its target.
/// - When `skip_symlinks` is `false`, a final symlink component returns an error
///   (`InvalidInput`), and non-regular files can be rejected by `compute_target`.
#[cfg(unix)]
fn chmod_entry_no_follow<F>(path: &Path, skip_symlinks: bool, compute_target: F) -> io::Result<()>
where
    F: FnOnce(u32, bool, bool) -> io::Result<Option<u32>>,
{
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::{ffi::OsStrExt, fs::PermissionsExt},
        },
    };

    let Some(file_name) = path.file_name() else {
        let dir = crate::utils::object::open_directory_tree_no_follow(path)?;
        let metadata = dir.metadata()?;
        let current_mode = metadata.permissions().mode();
        if let Some(target_mode) = compute_target(
            current_mode,
            metadata.file_type().is_file(),
            metadata.file_type().is_dir(),
        )? && (current_mode & 0o7777) != (target_mode & 0o7777)
        {
            dir.set_permissions(fs::Permissions::from_mode(target_mode))?;
        }
        return Ok(());
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_dir = crate::utils::object::open_directory_tree_no_follow(parent)?;
    let name = CString::new(file_name.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component contains interior NUL",
        )
    })?;

    // Fast path: open with O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK and fchmod.
    // SAFETY: `parent_dir` is a live directory descriptor and `name` is a
    // NUL-terminated single path component.
    let fd = unsafe {
        libc::openat(
            parent_dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd >= 0 {
        // SAFETY: `fd` was freshly returned by `openat` and ownership transfers here.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let metadata = file.metadata()?;
        let file_type = metadata.file_type();
        let current_mode = metadata.permissions().mode();
        if let Some(target_mode) =
            compute_target(current_mode, file_type.is_file(), file_type.is_dir())?
            && (current_mode & 0o7777) != (target_mode & 0o7777)
        {
            file.set_permissions(fs::Permissions::from_mode(target_mode))?;
        }
        return Ok(());
    }

    let open_err = io::Error::last_os_error();
    if is_nofollow_symlink_error(&open_err) {
        if skip_symlinks {
            return Ok(());
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to follow symlink",
        ));
    }
    if open_err.kind() != io::ErrorKind::PermissionDenied {
        return Err(open_err);
    }

    // Fallback for owned files/directories whose current mode lacks read access
    // (e.g. `0o000`): pin without following symlinks and chmod without requiring
    // `O_RDONLY` permission.
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `parent_dir` is a live directory descriptor and `name` is a
        // NUL-terminated single path component. `O_PATH | O_NOFOLLOW` pins the
        // target inode without requiring read/write permission and never follows
        // symlinks (`O_PATH` + `O_NOFOLLOW` opens the symlink itself, which we
        // immediately detect via `fstat` `S_IFLNK`).
        let path_fd = unsafe {
            libc::openat(
                parent_dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if path_fd < 0 {
            let err = io::Error::last_os_error();
            if is_nofollow_symlink_error(&err) {
                if skip_symlinks {
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to follow symlink",
                ));
            }
            return Err(err);
        }
        // SAFETY: `path_fd` was freshly returned by `openat` and owned here.
        let owned = unsafe { OwnedFd::from_raw_fd(path_fd) };
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `owned` is a valid `O_PATH` descriptor and `st` is writable.
        if unsafe { libc::fstat(owned.as_raw_fd(), st.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            if skip_symlinks {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        let is_file = kind == libc::S_IFREG;
        let is_dir = kind == libc::S_IFDIR;
        let current_mode = st.st_mode;
        if let Some(target_mode) = compute_target(current_mode, is_file, is_dir)?
            && (current_mode & 0o7777) != (target_mode & 0o7777)
        {
            let proc_fd =
                CString::new(format!("/proc/self/fd/{}", owned.as_raw_fd())).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid /proc/self/fd path")
                })?;
            // SAFETY: `owned` is pinned to the verified non-symlink inode for the
            // duration of the `chmod` call; `/proc/self/fd/<fd>` resolves directly
            // to that pinned inode without re-traversing the directory entry.
            if unsafe { libc::chmod(proc_fd.as_ptr(), target_mode as libc::mode_t) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = OwnedFd::from_raw_fd; // keep import clean across Unix targets
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `parent_dir` is a live directory descriptor, `name` is
        // NUL-terminated, and `st` is valid writable storage.
        if unsafe {
            libc::fstatat(
                parent_dir.as_raw_fd(),
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        let kind = st.st_mode & libc::S_IFMT;
        if kind == libc::S_IFLNK {
            if skip_symlinks {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
        let is_file = kind == libc::S_IFREG;
        let is_dir = kind == libc::S_IFDIR;
        let current_mode = u32::from(st.st_mode);
        if let Some(target_mode) = compute_target(current_mode, is_file, is_dir)?
            && (current_mode & 0o7777) != (target_mode & 0o7777)
        {
            // SAFETY: `parent_dir` is a live directory descriptor and `name` is
            // NUL-terminated; `AT_SYMLINK_NOFOLLOW` prevents following a symlink.
            if unsafe {
                libc::fchmodat(
                    parent_dir.as_raw_fd(),
                    name.as_ptr(),
                    target_mode as libc::mode_t,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

/// Adjust filesystem permissions of `path` based on `shared`.
///
/// On Windows, this is an explicit no-op. On Unix, this pins the target without
/// following symlinks (including `O_PATH`/no-follow fallback for owned files
/// without read permission) and applies `calc_shared_perm`.
#[cfg(unix)]
pub fn adjust_shared_perm(path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) {
        return Ok(());
    }

    if is_owner_only_path(path) {
        return Ok(());
    }

    let contextual = |err: io::Error| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to adjust shared permissions on '{}': {err}",
                path.display()
            ),
        )
    };

    chmod_entry_no_follow(path, true, |current_mode, is_file, is_dir| {
        if !is_file && !is_dir {
            return Ok(None);
        }
        Ok(Some(calc_shared_perm(current_mode, is_dir, shared)))
    })
    .map_err(contextual)
}

#[cfg(not(unix))]
pub fn adjust_shared_perm(_path: &Path, _shared: &SharedMode) -> io::Result<()> {
    Ok(())
}

/// Adjust a shared directory through a pinned handle without following symlinks.
#[cfg(unix)]
pub fn adjust_shared_directory(path: &Path, shared: &SharedMode) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if matches!(shared, SharedMode::Umask) || is_owner_only_path(path) {
        return Ok(());
    }
    let contextual = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot set shared permissions on directory '{}': {error}",
                path.display()
            ),
        )
    };
    // Pin every path component: a replaced or symlinked directory must not
    // redirect chmod to an unrelated filesystem object.
    let directory =
        crate::utils::object::open_directory_tree_no_follow(path).map_err(contextual)?;
    let metadata = directory.metadata().map_err(contextual)?;
    let current = metadata.permissions().mode();
    let target = calc_shared_perm(current, true, shared);
    if (current & 0o7777) != (target & 0o7777) {
        directory
            .set_permissions(fs::Permissions::from_mode(target))
            .map_err(contextual)?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn adjust_shared_directory(_path: &Path, _shared: &SharedMode) -> io::Result<()> {
    Ok(())
}

/// Adjust permissions for a loose object file and its parent fanout directory.
pub fn adjust_shared_perm_for_object(path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        adjust_shared_perm(parent, shared)?;
    }
    #[cfg(unix)]
    {
        let obj_mode = calc_shared_object_perm(shared);
        let contextual = |err: io::Error| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to adjust shared permissions on object '{}': {err}",
                    path.display()
                ),
            )
        };
        match chmod_entry_no_follow(path, true, |_current, is_file, _is_dir| {
            Ok(is_file.then_some(obj_mode))
        }) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(contextual(err)),
        }
    }
    Ok(())
}

/// Apply final shared-repository permissions to `pack_dir` and the open,
/// staged `.pack` and `.idx` file descriptors before either file is
/// hard-linked to its final public path.
pub fn adjust_shared_perm_for_staged_pack(
    pack_dir: &Path,
    pack_path: &Path,
    staged_pack: &fs::File,
    staged_index: &fs::File,
    shared: &SharedMode,
) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) {
        return Ok(());
    }
    if shared_perm_failpoint_active("pack-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on pack '{}': LIBRA_TEST_SHARED_PERM_FAIL=pack-chmod failpoint",
                pack_path.display()
            ),
        ));
    }
    adjust_shared_perm(pack_dir, shared)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let obj_mode = calc_shared_object_perm(shared);
        let idx_path = pack_path.with_extension("idx");
        for (file, display_path) in [(staged_pack, pack_path), (staged_index, &idx_path)] {
            let contextual = |err: io::Error| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to adjust shared permissions on pack file '{}': {err}",
                        display_path.display()
                    ),
                )
            };
            let metadata = file.metadata().map_err(contextual)?;
            if !metadata.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "failed to adjust shared permissions on pack file '{}': staged handle is not a regular file",
                        display_path.display()
                    ),
                ));
            }
            if (metadata.permissions().mode() & 0o7777) != obj_mode {
                file.set_permissions(fs::Permissions::from_mode(obj_mode))
                    .map_err(contextual)?;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (staged_pack, staged_index);
    }
    Ok(())
}

/// Adjust permissions for a pack file, its index, and the parent pack directory.
pub fn adjust_shared_perm_for_pack(pack_path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) {
        return Ok(());
    }
    if shared_perm_failpoint_active("pack-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on pack '{}': LIBRA_TEST_SHARED_PERM_FAIL=pack-chmod failpoint",
                pack_path.display()
            ),
        ));
    }
    if let Some(parent) = pack_path.parent() {
        adjust_shared_perm(parent, shared)?;
    }
    #[cfg(unix)]
    {
        let obj_mode = calc_shared_object_perm(shared);
        let idx_path = pack_path.with_extension("idx");
        for p in [pack_path, &idx_path] {
            let contextual = |err: io::Error| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to adjust shared permissions on pack file '{}': {err}",
                        p.display()
                    ),
                )
            };
            match chmod_entry_no_follow(p, true, |_current, is_file, _is_dir| {
                Ok(is_file.then_some(obj_mode))
            }) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(contextual(err)),
            }
        }
    }
    Ok(())
}

/// Adjust permissions for the SQLite database and its sidecars (`-wal`, `-shm`, `-journal`).
pub fn adjust_shared_perm_for_db(db_path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) || is_owner_only_path(db_path) {
        return Ok(());
    }
    if shared_perm_failpoint_active("db-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on database '{}': LIBRA_TEST_SHARED_PERM_FAIL=db-chmod failpoint",
                db_path.display()
            ),
        ));
    }
    adjust_shared_perm(db_path, shared)?;
    adjust_shared_perm_for_db_sidecars(db_path, shared)
}

/// Adjust permissions for existing SQLite sidecars (`-wal`, `-shm`, `-journal`) of `db_path`.
pub fn adjust_shared_perm_for_db_sidecars(db_path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) || is_owner_only_path(db_path) {
        return Ok(());
    }
    let db_str = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = db_path.with_file_name(format!("{db_str}{suffix}"));
        match adjust_shared_perm(&sidecar, shared) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Adjust permissions for an operation scope lease directory (`.libra/info` or `.libra`).
pub fn adjust_shared_perm_for_lease_dir(path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) || is_owner_only_path(path) {
        return Ok(());
    }
    if shared_perm_failpoint_active("lease-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on lease directory '{}': LIBRA_TEST_SHARED_PERM_FAIL=lease-chmod failpoint",
                path.display()
            ),
        ));
    }
    adjust_shared_perm(path, shared)
}

/// Adjust permissions for the repository maintenance lock file (`.libra/maintenance.lock`).
pub fn adjust_shared_perm_for_maintenance_lock(path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) || is_owner_only_path(path) {
        return Ok(());
    }
    if shared_perm_failpoint_active("maintenance-lock-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on maintenance lock '{}': LIBRA_TEST_SHARED_PERM_FAIL=maintenance-lock-chmod failpoint",
                path.display()
            ),
        ));
    }
    adjust_shared_perm(path, shared)
}

/// Adjust permissions for object-index repair directories, lock files, and durable markers.
pub fn adjust_shared_perm_for_object_index(path: &Path, shared: &SharedMode) -> io::Result<()> {
    if matches!(shared, SharedMode::Umask) || is_owner_only_path(path) {
        return Ok(());
    }
    if shared_perm_failpoint_active("object-index-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on object-index repair path '{}': LIBRA_TEST_SHARED_PERM_FAIL=object-index-chmod failpoint",
                path.display()
            ),
        ));
    }
    adjust_shared_perm(path, shared)
}

/// Restore Git's 0644 baseline for a metadata file created by an atomic
/// write, then apply the repository's shared mode in a single descriptor-pinned
/// `fchmod` without following symlinks. Git creates `COMMIT_EDITMSG`, the
/// operation pointer and similar files with the normal umask baseline, so a
/// group-shared repository sees 0664 rather than 0660.
pub fn reset_metadata_file_perm(path: &Path) -> io::Result<()> {
    if is_owner_only_path(path) {
        return Ok(());
    }
    if path.file_name() == Some(std::ffi::OsStr::new("COMMIT_EDITMSG"))
        && shared_perm_failpoint_active("commit-editmsg-chmod")
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on '{}': LIBRA_TEST_SHARED_PERM_FAIL=commit-editmsg-chmod failpoint",
                path.display()
            ),
        ));
    }
    if path.file_name() == Some(std::ffi::OsStr::new("operation-pointer.json"))
        && shared_perm_failpoint_active("operation-pointer-chmod")
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on '{}': LIBRA_TEST_SHARED_PERM_FAIL=operation-pointer-chmod failpoint",
                path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        let target_mode = match get_shared_mode_for_path(path)? {
            Some(shared) => calc_shared_perm(0o644, false, &shared),
            None => 0o644,
        };
        chmod_entry_no_follow(path, true, |_current, is_file, _is_dir| {
            Ok(is_file.then_some(target_mode))
        })
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!(
                    "failed to adjust shared permissions on '{}': {err}",
                    path.display()
                ),
            )
        })?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Compute the exact final Unix mode for a repository index file (`.libra/index`)
/// from Git's `0644` baseline and `shared`, without any intermediate widening step.
///
/// Examples:
/// - `SharedMode::Group` / `SharedMode::All` → `0664`
/// - `SharedMode::Numeric { bits: 0o640, .. }` → `0640`
/// - `SharedMode::Umask` → `0644`
pub fn compute_shared_index_mode(shared: &SharedMode) -> u32 {
    calc_shared_perm(0o644, false, shared)
}

fn apply_shared_index_perm_to_file(
    file: &fs::File,
    target_index_path: &Path,
    shared_mode: &SharedMode,
) -> io::Result<()> {
    if shared_perm_failpoint_active("index-chmod") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "failed to adjust shared permissions on index '{}': LIBRA_TEST_SHARED_PERM_FAIL=index-chmod failpoint",
                target_index_path.display()
            ),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let final_mode = compute_shared_index_mode(shared_mode);
        file.set_permissions(fs::Permissions::from_mode(final_mode))
            .map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to adjust shared permissions on index '{}': {err}",
                        target_index_path.display()
                    ),
                )
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (file, shared_mode);
    }
    Ok(())
}

/// Apply the repository's final shared index mode directly on an open file
/// descriptor (e.g. a staging temp file before atomic rename).
///
/// This performs a single `fchmod` to [`compute_shared_index_mode`] without
/// following symlinks or temporarily widening permissions.
pub fn adjust_shared_perm_for_index_file(
    file: &fs::File,
    target_index_path: &Path,
) -> io::Result<()> {
    if is_owner_only_path(target_index_path) {
        return Ok(());
    }
    if let Some(shared_mode) = get_shared_mode_for_path(target_index_path)?
        && !matches!(shared_mode, SharedMode::Umask)
    {
        apply_shared_index_perm_to_file(file, target_index_path, &shared_mode)?;
    }
    Ok(())
}

/// Adjust permissions for the repository index file (`.libra/index`).
///
/// Opens the index via descriptor-pinned `O_NOFOLLOW | O_NONBLOCK` traversal
/// (rejecting symlinks and non-regular files) and applies the single final mode
/// from [`compute_shared_index_mode`] via `fchmod` with zero intermediate
/// permission widening.
pub fn adjust_shared_perm_for_index(index_path: &Path) -> io::Result<()> {
    if is_owner_only_path(index_path) {
        return Ok(());
    }
    if let Some(shared_mode) = get_shared_mode_for_path(index_path)?
        && !matches!(shared_mode, SharedMode::Umask)
    {
        if shared_perm_failpoint_active("index-chmod") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "failed to adjust shared permissions on index '{}': LIBRA_TEST_SHARED_PERM_FAIL=index-chmod failpoint",
                    index_path.display()
                ),
            ));
        }
        #[cfg(unix)]
        {
            let contextual = |err: io::Error| {
                io::Error::new(
                    err.kind(),
                    format!(
                        "failed to adjust shared permissions on index '{}': {err}",
                        index_path.display()
                    ),
                )
            };
            let target_mode = compute_shared_index_mode(&shared_mode);
            chmod_entry_no_follow(index_path, false, |_current, is_file, _is_dir| {
                if !is_file {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "index path is not a regular file",
                    ));
                }
                Ok(Some(target_mode))
            })
            .map_err(contextual)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn shared_directory_rejects_symlinks_and_preserves_private_paths() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).unwrap();
        let link = temp.path().join("linked");
        symlink(&outside, &link).unwrap();
        let error = adjust_shared_directory(&link, &SharedMode::Group).unwrap_err();
        assert!(error.to_string().contains(link.to_str().unwrap()));
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        let private = temp.path().join("vault.db");
        fs::write(&private, b"private").unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
        adjust_shared_directory(&private, &SharedMode::Group).unwrap();
        assert_eq!(
            fs::metadata(&private).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[test]
    fn test_calc_shared_perm_table() {
        // Group mode (shared == PERM_GROUP in Git)
        let group = SharedMode::Group;
        // Non-executable regular file (0644 -> 0664)
        assert_eq!(calc_shared_perm(0o644, false, &group), 0o664);
        assert_eq!(calc_shared_perm(0o600, false, &group), 0o660);
        // Executable regular file (0755 -> 0775)
        assert_eq!(calc_shared_perm(0o755, false, &group), 0o775);
        // Read-only regular file (0444 -> 0664)
        assert_eq!(calc_shared_perm(0o444, false, &group), 0o664);
        // Directory (0755 -> 02775)
        assert_eq!(calc_shared_perm(0o755, true, &group), 0o2775);
        assert_eq!(calc_shared_perm(0o700, true, &group), 0o2770);

        // All mode (shared == PERM_EVERYBODY in Git)
        let all = SharedMode::All;
        assert_eq!(calc_shared_perm(0o644, false, &all), 0o664);
        assert_eq!(calc_shared_perm(0o755, false, &all), 0o775);
        assert_eq!(calc_shared_perm(0o755, true, &all), 0o2775);

        // Numeric modes (0660 -> dir 02770, file 0660)
        let num_660 = SharedMode::Numeric {
            raw: "0660".to_string(),
            bits: 0o660,
        };
        assert_eq!(calc_shared_perm(0o644, false, &num_660), 0o660);
        assert_eq!(calc_shared_perm(0o755, true, &num_660), 0o2770);

        // Numeric modes (0640 -> dir 02750, file 0640)
        let num_640 = SharedMode::Numeric {
            raw: "0640".to_string(),
            bits: 0o640,
        };
        assert_eq!(calc_shared_perm(0o644, false, &num_640), 0o640);
        assert_eq!(calc_shared_perm(0o755, true, &num_640), 0o2750);

        // Numeric modes (0600 -> dir 0700, file 0600)
        let num_600 = SharedMode::Numeric {
            raw: "0600".to_string(),
            bits: 0o600,
        };
        assert_eq!(calc_shared_perm(0o644, false, &num_600), 0o600);
        assert_eq!(calc_shared_perm(0o755, true, &num_600), 0o700);

        // Umask leaves modes unchanged
        let umask = SharedMode::Umask;
        assert_eq!(calc_shared_perm(0o644, false, &umask), 0o644);
        assert_eq!(calc_shared_perm(0o755, true, &umask), 0o755);
    }

    #[test]
    fn test_calc_shared_object_perm() {
        assert_eq!(calc_shared_object_perm(&SharedMode::Group), 0o444);
        assert_eq!(calc_shared_object_perm(&SharedMode::All), 0o444);
        assert_eq!(calc_shared_object_perm(&SharedMode::Umask), 0o444);

        let num_640 = SharedMode::Numeric {
            raw: "0640".to_string(),
            bits: 0o640,
        };
        assert_eq!(calc_shared_object_perm(&num_640), 0o440);

        let num_660 = SharedMode::Numeric {
            raw: "0660".to_string(),
            bits: 0o660,
        };
        assert_eq!(calc_shared_object_perm(&num_660), 0o440);

        let num_600 = SharedMode::Numeric {
            raw: "0600".to_string(),
            bits: 0o600,
        };
        assert_eq!(calc_shared_object_perm(&num_600), 0o400);
    }

    #[test]
    fn test_process_cache_and_short_circuit() {
        let dummy_root = PathBuf::from("/nonexistent/repo/.libra");
        clear_cached_repo_shared_mode(Some(&dummy_root));

        // Cache insertion and retrieval
        set_cached_repo_shared_mode(dummy_root.clone(), Some(SharedMode::Group));
        assert_eq!(
            get_repo_shared_mode(&dummy_root).unwrap(),
            Some(SharedMode::Group)
        );

        // Clear specific cache entry
        clear_cached_repo_shared_mode(Some(&dummy_root));

        // Non-shared short-circuit
        assert_eq!(calc_shared_perm(0o644, false, &SharedMode::Umask), 0o644);
        assert!(matches!(
            adjust_shared_perm(Path::new("/nonexistent"), &SharedMode::Umask),
            Ok(())
        ));
    }

    #[test]
    fn test_compute_shared_index_mode() {
        assert_eq!(compute_shared_index_mode(&SharedMode::Umask), 0o644);
        assert_eq!(compute_shared_index_mode(&SharedMode::Group), 0o664);
        assert_eq!(compute_shared_index_mode(&SharedMode::All), 0o664);
        assert_eq!(
            compute_shared_index_mode(&SharedMode::parse("0640").unwrap()),
            0o640
        );
        assert_eq!(
            compute_shared_index_mode(&SharedMode::parse("0660").unwrap()),
            0o660
        );
        assert_eq!(
            compute_shared_index_mode(&SharedMode::parse("0600").unwrap()),
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn adjust_shared_perm_for_index_rejects_symlink_and_sets_exact_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let dot_libra = temp.path().join(".libra");
        fs::create_dir(&dot_libra).unwrap();
        // Register a numeric 0640 shared mode for this repo root.
        let mode_0640 = SharedMode::parse("0640").unwrap();
        set_cached_repo_shared_mode(dot_libra.clone(), Some(mode_0640));

        // 1. Symlink at `.libra/index` must be rejected and target must NOT be chmodded.
        let outside_target = temp.path().join("outside_secret");
        fs::write(&outside_target, b"secret").unwrap();
        fs::set_permissions(&outside_target, fs::Permissions::from_mode(0o600)).unwrap();
        let symlink_index = dot_libra.join("index");
        symlink(&outside_target, &symlink_index).unwrap();

        let err = adjust_shared_perm_for_index(&symlink_index)
            .expect_err("adjust_shared_perm_for_index must reject a symlink");
        assert!(
            err.to_string().contains("shared permissions"),
            "expected contextual error, got: {err}"
        );
        assert_eq!(
            fs::metadata(&outside_target).unwrap().permissions().mode() & 0o7777,
            0o600,
            "symlink target permissions must not be modified"
        );
        fs::remove_file(&symlink_index).unwrap();

        // 2. Regular index file receives exact mode 0640 in one step.
        fs::write(&symlink_index, b"index-bytes").unwrap();
        fs::set_permissions(&symlink_index, fs::Permissions::from_mode(0o600)).unwrap();
        adjust_shared_perm_for_index(&symlink_index).unwrap();
        assert_eq!(
            fs::metadata(&symlink_index).unwrap().permissions().mode() & 0o7777,
            0o640,
            "index must have exact mode 0640"
        );

        // 3. FD-based helper sets exact mode 0640 directly on the open staging file.
        let staged_path = dot_libra.join("staged_index");
        let staged = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&staged_path)
            .unwrap();
        staged
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        adjust_shared_perm_for_index_file(&staged, &symlink_index).unwrap();
        assert_eq!(
            staged.metadata().unwrap().permissions().mode() & 0o7777,
            0o640,
            "staged index fd must have exact mode 0640"
        );

        // 4. Group mode sets 0664 directly via fd.
        set_cached_repo_shared_mode(dot_libra.clone(), Some(SharedMode::Group));
        staged
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        adjust_shared_perm_for_index_file(&staged, &symlink_index).unwrap();
        assert_eq!(
            staged.metadata().unwrap().permissions().mode() & 0o7777,
            0o664,
            "staged index fd must have exact mode 0664 in group repo"
        );

        clear_cached_repo_shared_mode(Some(&dot_libra));
    }

    #[cfg(unix)]
    #[test]
    fn adjust_shared_perm_never_follows_symlinks_or_chmods_targets() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let outside_file = temp.path().join("outside_secret.txt");
        fs::write(&outside_file, b"secret").unwrap();
        fs::set_permissions(&outside_file, fs::Permissions::from_mode(0o600)).unwrap();

        let outside_dir = temp.path().join("outside_dir");
        fs::create_dir(&outside_dir).unwrap();
        fs::set_permissions(&outside_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let repo_dir = temp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        fs::set_permissions(&repo_dir, fs::Permissions::from_mode(0o700)).unwrap();

        // 1. Symlink to an outside regular file is skipped cleanly and never chmodded.
        let file_link = repo_dir.join("file_link");
        symlink(&outside_file, &file_link).unwrap();
        adjust_shared_perm(&file_link, &SharedMode::All).unwrap();
        assert_eq!(
            fs::metadata(&outside_file).unwrap().permissions().mode() & 0o7777,
            0o600,
            "symlink target file must never be chmodded"
        );

        // 2. Symlink to an outside directory is skipped cleanly and never chmodded.
        let dir_link = repo_dir.join("dir_link");
        symlink(&outside_dir, &dir_link).unwrap();
        adjust_shared_perm(&dir_link, &SharedMode::All).unwrap();
        assert_eq!(
            fs::metadata(&outside_dir).unwrap().permissions().mode() & 0o7777,
            0o700,
            "symlink target directory must never be chmodded"
        );

        // 3. Dangling symlink is skipped cleanly without error.
        let dangling_link = repo_dir.join("dangling_link");
        symlink(temp.path().join("does_not_exist"), &dangling_link).unwrap();
        adjust_shared_perm(&dangling_link, &SharedMode::Group).unwrap();

        // 4. Path traversing through a symlinked parent directory is rejected.
        let nested_in_outside = outside_dir.join("nested.txt");
        fs::write(&nested_in_outside, b"nested").unwrap();
        fs::set_permissions(&nested_in_outside, fs::Permissions::from_mode(0o600)).unwrap();
        let traversed = dir_link.join("nested.txt");
        assert!(
            adjust_shared_perm(&traversed, &SharedMode::All).is_err(),
            "adjust_shared_perm must reject paths with symlinked parent components"
        );
        assert_eq!(
            fs::metadata(&nested_in_outside)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o600,
            "file behind symlinked parent must never be chmodded"
        );

        // 5. Real regular files and real directories are adjusted via pinned fd.
        let real_file = repo_dir.join("real.txt");
        fs::write(&real_file, b"ok").unwrap();
        fs::set_permissions(&real_file, fs::Permissions::from_mode(0o600)).unwrap();
        adjust_shared_perm(&real_file, &SharedMode::Group).unwrap();
        assert_eq!(
            fs::metadata(&real_file).unwrap().permissions().mode() & 0o7777,
            0o660
        );

        adjust_shared_perm(&repo_dir, &SharedMode::Group).unwrap();
        assert_eq!(
            fs::metadata(&repo_dir).unwrap().permissions().mode() & 0o7777,
            0o2770
        );

        // 6. Object and metadata helpers also refuse to chmod symlink targets.
        let obj_link = repo_dir.join("obj_link");
        symlink(&outside_file, &obj_link).unwrap();
        adjust_shared_perm_for_object(&obj_link, &SharedMode::All).unwrap();
        assert_eq!(
            fs::metadata(&outside_file).unwrap().permissions().mode() & 0o7777,
            0o600
        );
        reset_metadata_file_perm(&obj_link).unwrap();
        assert_eq!(
            fs::metadata(&outside_file).unwrap().permissions().mode() & 0o7777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn adjust_shared_perm_for_staged_pack_sets_exact_object_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let pack_dir = temp.path().join("pack");
        fs::create_dir(&pack_dir).unwrap();
        fs::set_permissions(&pack_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let staged_pack_path = temp.path().join("staged.pack");
        let staged_idx_path = temp.path().join("staged.idx");
        let staged_pack = fs::File::create(&staged_pack_path).unwrap();
        let staged_idx = fs::File::create(&staged_idx_path).unwrap();
        staged_pack
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        staged_idx
            .set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();

        let final_pack = pack_dir.join("pack-test.pack");
        let mode_0640 = SharedMode::parse("0640").unwrap();
        adjust_shared_perm_for_staged_pack(
            &pack_dir,
            &final_pack,
            &staged_pack,
            &staged_idx,
            &mode_0640,
        )
        .unwrap();

        assert_eq!(
            staged_pack.metadata().unwrap().permissions().mode() & 0o7777,
            0o440
        );
        assert_eq!(
            staged_idx.metadata().unwrap().permissions().mode() & 0o7777,
            0o440
        );
        assert_eq!(
            fs::metadata(&pack_dir).unwrap().permissions().mode() & 0o7777,
            0o2750
        );
    }

    #[cfg(unix)]
    #[test]
    fn adjust_shared_perm_repairs_unreadable_owned_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("mode_0000_owned.bin");
        fs::write(&file, b"owned payload").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();

        adjust_shared_perm_for_object(&file, &SharedMode::Group).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o444,
            "shared object repair must succeed even when owned file starts at mode 0000"
        );

        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let mode_0640 = SharedMode::parse("0640").unwrap();
        adjust_shared_perm(&file, &mode_0640).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
            0o640,
            "numeric shared repair must succeed even when owned file starts at mode 0000"
        );
    }

    #[test]
    fn read_shared_mode_sqlite_distinguishes_absent_table_from_wrong_object_type() {
        use sea_orm::ConnectionTrait;

        let temp = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let no_table = temp.path().join("no_table.db");
        let view_instead = temp.path().join("view_instead.db");

        rt.block_on(async {
            for (path, ddl) in [
                (&no_table, "CREATE TABLE other (id INTEGER PRIMARY KEY);"),
                (
                    &view_instead,
                    "CREATE TABLE backing (k TEXT, v TEXT); CREATE VIEW config_kv AS SELECT k, v FROM backing;",
                ),
            ] {
                let target = path.to_path_buf();
                let mut opts = sea_orm::ConnectOptions::new("sqlite://shared-perm-test");
                opts.max_connections(1);
                opts.sqlx_logging(false);
                opts.map_sqlx_sqlite_opts(move |sqlite_opts| {
                    sqlite_opts.filename(&target).create_if_missing(true)
                });
                let conn = sea_orm::Database::connect(opts).await.unwrap();
                conn.execute_unprepared(ddl).await.unwrap();
                conn.close().await.unwrap();
            }
        });

        assert_eq!(
            read_shared_mode_sqlite_inline(&no_table).unwrap(),
            None,
            "absent config_kv table in minimal SQLite fixture must report unconfigured (None)"
        );

        let err = read_shared_mode_sqlite_inline(&view_instead)
            .expect_err("view named config_kv must fail closed instead of looking absent");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("view") && err.to_string().contains("config_kv"),
            "unexpected error for wrong config_kv object type: {err}"
        );
    }
}
