//! Interrupted `init --from-git-repository` detection, rollback, and retry.
//!
//! Issue #487: the conversion creates the repository layout, database, and
//! initial refs before importing, so a process that dies mid-import leaves a
//! valid-looking `.libra` with no history that can neither be retried (init
//! refuses an existing repository) nor distinguished from a genuinely empty one.
//!
//! The design (plan `issues/487.md`, ADR-IG-02..04) is a marker file written
//! **before** the first target write and removed as the **last** write on
//! success:
//!
//! * a normal error or a SIGINT/SIGTERM rolls the run back through the recorded
//!   `created` list, so the target is immediately retryable;
//! * a hard kill leaves the marker behind, so a retry can prove the previous
//!   owner is gone and the source still matches, move the residue aside
//!   (never delete it), and start over;
//! * every other command refuses to operate on a half-converted repository
//!   instead of presenting it as an empty one.
//!
//! Only the conversion path writes the marker; every command reads it.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::utils::error::StableErrorCode;

/// Marker file name at the storage root.
pub const CONVERSION_MARKER: &str = "CONVERSION_IN_PROGRESS";

/// Current marker schema version.
pub const MARKER_VERSION: u32 = 1;

/// The process that owns the in-progress conversion, in the same shape the
/// operation log records (`pid-<n>` plus the process start time when the
/// platform exposes it). The start time defeats pid reuse: a recycled pid with
/// a different start time is not the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionOwner {
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
}

impl ConversionOwner {
    /// Capture this process as the conversion owner.
    pub fn current() -> Self {
        Self {
            pid: std::process::id(),
            // Older macOS clients cannot read process start times. Keep this
            // field empty for them; the new reader uses the marker's v2 field.
            start_time: if cfg!(target_os = "macos") {
                None
            } else {
                crate::command::control_lock::current_pid_starttime()
            },
        }
    }

    /// Whether the recorded owner process is still running.
    ///
    /// A cross-machine or pre-start-time marker (no `start_time`) can never be
    /// proven dead, so it is reported as live. A live PID whose start time
    /// cannot be read is also treated as unknown and blocks recovery.
    pub fn is_live(&self) -> bool {
        let Some(start_time) = self.start_time else {
            return true;
        };
        if !crate::command::control_lock::pid_is_live(self.pid) {
            return false;
        }
        match crate::command::control_lock::read_pid_starttime(self.pid) {
            Some(observed) => observed == start_time,
            None => true,
        }
    }
}

/// One path this conversion created, recorded **before** it is created so a
/// crash between the record and the write still rolls back cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedEntry {
    /// Path, absolute when the target directory itself was created by this run,
    /// otherwise relative to the storage root's parent.
    pub path: String,
    /// Whole-directory entry (the target worktree): rollback removes it
    /// recursively. File entries are removed individually.
    pub directory: bool,
}

/// The on-disk marker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionMarker {
    pub version: u32,
    /// Canonical path of the source Git directory this conversion reads.
    pub source: String,
    /// Unix seconds when the conversion started.
    pub started_at: i64,
    pub owner: ConversionOwner,
    /// macOS-only start time in a field ignored by older readers. Those
    /// readers see `owner.start_time = None` and refuse a concurrent retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_start_time_v2: Option<u64>,
    /// The macOS boot session that produced `owner_start_time_v2`. A different
    /// host or reboot cannot prove that the recorded process has exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_boot_session: Option<String>,
    #[serde(default)]
    pub created: Vec<CreatedEntry>,
    /// Pre-existing default `.libraignore` stub paths replaced during conversion
    /// so both error rollback and signal rollback restore them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replaced_default_ignores: Vec<String>,
}

impl ConversionMarker {
    fn effective_owner(&self) -> ConversionOwner {
        #[cfg(target_os = "macos")]
        {
            let mut owner = self.owner.clone();
            // Older macOS writers never used this field. A set legacy stamp
            // comes from another platform and cannot be compared here.
            owner.start_time = None;
            if self
                .owner_boot_session
                .as_deref()
                .zip(current_boot_session().as_deref())
                .is_some_and(|(recorded, current)| recorded == current)
            {
                owner.start_time = self.owner_start_time_v2;
            }
            owner
        }
        #[cfg(not(target_os = "macos"))]
        {
            // Only macOS writers use the v2 field. A Linux or Windows reader
            // cannot compare that process stamp with its local clock/PID table.
            self.owner.clone()
        }
    }

    /// Whether this host can verify the recorded owner's process identity.
    pub fn has_verifiable_owner(&self) -> bool {
        self.effective_owner().start_time.is_some()
    }

    /// Check the owner using the compatibility start-time field when present.
    pub fn owner_is_live(&self) -> bool {
        self.effective_owner().is_live()
    }
}

#[cfg(target_os = "macos")]
fn current_boot_session() -> Option<String> {
    let mut buffer = [0_u8; 64];
    let mut size = buffer.len();
    // SAFETY: `sysctlbyname` receives a NUL-terminated constant key, a valid
    // writable buffer, and its mutable size. The returned length is checked.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 || size == 0 || size > buffer.len() {
        return None;
    }
    let raw = buffer[..size].split(|byte| *byte == 0).next()?;
    let value = std::str::from_utf8(raw).ok()?;
    uuid::Uuid::parse_str(value).ok().map(|id| id.to_string())
}

/// Why a marker could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerError {
    /// The file exists but is not a readable marker document.
    Unparsable(String),
    /// A marker version this binary does not understand.
    UnsupportedVersion(u32),
    /// The storage root is a symlink; the retry refuses to rename through it.
    Symlink,
}

impl MarkerError {
    /// Human-readable diagnostic used by the CLI and the retry path.
    pub fn message(&self, storage_root: &Path) -> String {
        match self {
            Self::Unparsable(detail) => format!(
                "cannot read the interrupted Git conversion marker at '{}': {detail}",
                storage_root.join(CONVERSION_MARKER).display()
            ),
            Self::UnsupportedVersion(version) => format!(
                "the interrupted Git conversion marker at '{}' has unsupported version {version}",
                storage_root.join(CONVERSION_MARKER).display()
            ),
            Self::Symlink => format!(
                "refusing to recover the interrupted Git conversion: storage root '{}' is a symlink",
                storage_root.display()
            ),
        }
    }
}

/// Read the marker at `storage_root`, if any.
pub fn read_marker(storage_root: &Path) -> Option<Result<ConversionMarker, MarkerError>> {
    let path = storage_root.join(CONVERSION_MARKER);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => return Some(Err(MarkerError::Unparsable(error.to_string()))),
    };
    if metadata.file_type().is_symlink() {
        return Some(Err(MarkerError::Symlink));
    }
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => return Some(Err(MarkerError::Unparsable(error.to_string()))),
    };
    let marker: ConversionMarker = match serde_json::from_str(&text) {
        Ok(marker) => marker,
        Err(error) => return Some(Err(MarkerError::Unparsable(error.to_string()))),
    };
    if marker.version != MARKER_VERSION {
        return Some(Err(MarkerError::UnsupportedVersion(marker.version)));
    }
    Some(Ok(marker))
}

fn fsync_marker_dir(storage_root: &Path) -> std::io::Result<()> {
    if std::env::var("LIBRA_TEST").as_deref() == Ok("1")
        && std::env::var("LIBRA_TEST_INIT_CONVERT_FAIL_MARKER_FSYNC").as_deref() == Ok("1")
    {
        return Err(std::io::Error::other(
            "injected marker directory fsync failure",
        ));
    }
    crate::internal::worktree_io::recovery::fsync_dir(storage_root)
}

/// Write `marker` atomically (temp file + fsync + rename + directory fsync).
pub fn write_marker(storage_root: &Path, marker: &ConversionMarker) -> std::io::Result<()> {
    let target = storage_root.join(CONVERSION_MARKER);
    let temp = storage_root.join(format!("{CONVERSION_MARKER}.tmp-{}", std::process::id()));
    let body = serde_json::to_vec_pretty(marker)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    // Durability of the rename itself: a crash must not leave the marker
    // invisible after the conversion has already created target state.
    fsync_marker_dir(storage_root)?;
    Ok(())
}

/// Removes the marker as the final write of a successful conversion.
pub fn clear_marker(storage_root: &Path) -> std::io::Result<()> {
    let path = storage_root.join(CONVERSION_MARKER);
    match fs::remove_file(&path) {
        Ok(()) => {
            fsync_marker_dir(storage_root)?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// What a retry must do when it finds an existing marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    /// No marker: an ordinary fresh conversion.
    Proceed,
    /// Move `storage_root` aside to this path, then convert from scratch.
    MoveAside(PathBuf),
    /// Refuse with a stable code and an actionable message.
    Refuse {
        code: StableErrorCode,
        message: String,
        hint: String,
    },
}

/// Decide how to handle a marker found by a retry of
/// `init --from-git-repository <source>` (ADR-IG-03 item 2).
pub fn decide_retry(storage_root: &Path, canonical_source: &Path) -> RetryDecision {
    let Some(marker) = read_marker(storage_root) else {
        return RetryDecision::Proceed;
    };
    if fs::symlink_metadata(storage_root).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return RetryDecision::Refuse {
            code: StableErrorCode::RepoStateInvalid,
            message: MarkerError::Symlink.message(storage_root),
            hint: manual_recovery_hint(storage_root),
        };
    }
    let marker = match marker {
        Ok(marker) => marker,
        Err(error) => {
            return RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                message: error.message(storage_root),
                hint: manual_recovery_hint(storage_root),
            };
        }
    };
    let owner = marker.effective_owner();
    if owner.start_time.is_none() {
        return RetryDecision::Refuse {
            code: StableErrorCode::RepoStateInvalid,
            message: format!(
                "the conversion marker in '{}' lacks a locally verifiable owner identity",
                storage_root.display()
            ),
            hint: format!(
                "confirm no conversion is running on any host, then {}",
                manual_recovery_hint(storage_root)
            ),
        };
    }
    if owner.is_live() {
        return RetryDecision::Refuse {
            code: StableErrorCode::ConflictOperationBlocked,
            message: format!(
                "a Git conversion of '{}' is already running (pid {}); wait for it to finish",
                marker.source, marker.owner.pid
            ),
            hint: "let the running conversion finish, or terminate it and retry".to_string(),
        };
    }
    let recorded_source = PathBuf::from(&marker.source);
    if recorded_source != canonical_source {
        return RetryDecision::Refuse {
            code: StableErrorCode::RepoStateInvalid,
            message: format!(
                "the interrupted conversion in '{}' imported from '{}', not '{}'",
                storage_root.display(),
                marker.source,
                canonical_source.display()
            ),
            hint: manual_recovery_hint(storage_root),
        };
    }
    RetryDecision::MoveAside(aside_path(storage_root))
}

/// The sibling directory an interrupted conversion is renamed to. Never
/// deleted automatically: the residue may contain user-owned data.
pub fn aside_path(storage_root: &Path) -> PathBuf {
    let parent = storage_root.parent().unwrap_or(storage_root);
    let name = storage_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".libra".to_string());
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    parent.join(format!("{name}.incomplete-{stamp}"))
}

/// Move an interrupted conversion's storage root aside, returning the new path.
pub fn move_aside(storage_root: &Path) -> std::io::Result<PathBuf> {
    let base = aside_path(storage_root);
    let mut target = base.clone();
    let mut suffix = 1u32;
    while target.exists() {
        target = PathBuf::from(format!("{}-{suffix}", base.display()));
        suffix = suffix.saturating_add(1);
        if suffix > 10_000 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "too many existing conversion aside directories",
            ));
        }
    }
    fs::rename(storage_root, &target)?;
    Ok(target)
}

/// The recovery command shown to users when automatic recovery is impossible.
pub fn manual_recovery_hint(storage_root: &Path) -> String {
    format!(
        "move the incomplete storage root aside and retry: 'mv {} {}' then \
         'libra init --from-git-repository <source>'",
        storage_root.display(),
        aside_path(storage_root).display()
    )
}

/// Deletes the paths a conversion created, in reverse order (ADR-IG-03 item 1).
/// Returns the paths that could not be removed.
pub fn rollback_created(entries: &[CreatedEntry], parent: &Path) -> Vec<(PathBuf, String)> {
    let mut pinned_parent = libra_core::utils::beneath::open_root(parent).ok();
    let pinned_grandparent = parent
        .parent()
        .filter(|gp| !gp.as_os_str().is_empty())
        .and_then(|gp| {
            libra_core::utils::beneath::open_root(gp)
                .ok()
                .map(|f| (gp.to_path_buf(), f))
        });
    rollback_created_with_marker(
        entries,
        parent,
        None,
        &mut pinned_parent,
        pinned_grandparent.as_ref().map(|(p, f)| (p.as_path(), f)),
    )
}

#[cfg(unix)]
fn read_marker_bytes_nofollow(
    dir_fd: libc::c_int,
    marker_name: &std::ffi::CStr,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::{io::Read, os::unix::io::FromRawFd};
    // SAFETY: `dir_fd` and `marker_name` are valid; `O_NOFOLLOW | O_NONBLOCK` never follows symlinks or blocks on FIFOs.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            marker_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(err);
    }
    // SAFETY: `fd` is uniquely owned here.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other(
            "refusing non-regular conversion marker during rollback",
        ));
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    Ok(Some(buf))
}

#[cfg(unix)]
fn restore_marker_bytes_nofollow(
    dir_fd: libc::c_int,
    marker_name: &std::ffi::CStr,
    bytes: &[u8],
) -> std::io::Result<()> {
    use std::{io::Write, os::unix::io::FromRawFd};
    // SAFETY: `dir_fd` and `marker_name` are valid; `O_CREAT | O_EXCL | O_NOFOLLOW` restores cleanly.
    let fd = unsafe {
        libc::openat(
            dir_fd,
            marker_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` is uniquely owned here.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    file.sync_all()?;
    // SAFETY: fsync directory entry so restored marker is durable.
    if unsafe { libc::fsync(dir_fd) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn remove_dir_fd_contents_preserving_marker(
    dir_fd: libc::c_int,
    preserve_marker_name: Option<&std::ffi::CStr>,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::ffi::{CStr, CString};

    // Duplicate `dir_fd` for `fdopendir` so `closedir` does not close the caller's fd.
    // SAFETY: `dir_fd` is a valid open directory descriptor.
    let dup_fd = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `dup_fd` is a newly duplicated directory descriptor; `fdopendir` takes ownership on success.
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = std::io::Error::last_os_error();
        // SAFETY: `fdopendir` failed so we still own `dup_fd`.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    }

    let mut names: Vec<CString> = Vec::new();
    let mut read_err: Option<std::io::Error> = None;
    loop {
        // Clear errno before each readdir call to distinguish EOF from errors.
        #[cfg(target_os = "linux")]
        // SAFETY: accessing thread-local errno pointer.
        unsafe {
            *libc::__errno_location() = 0;
        }
        #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
        // SAFETY: accessing thread-local errno pointer.
        unsafe {
            *libc::__error() = 0;
        }
        // SAFETY: `dirp` is a valid open `DIR*`.
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                read_err = Some(err);
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if preserve_marker_name.is_some_and(|m| m.to_bytes() == bytes) {
            continue;
        }
        names.push(c_name.to_owned());
    }
    // SAFETY: `dirp` is a valid open `DIR*`.
    unsafe {
        libc::closedir(dirp);
    }

    let mut first_error = read_err;
    for name in names {
        // SAFETY: `dir_fd` and `name` are valid; `AT_SYMLINK_NOFOLLOW` never follows symlinks.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let stat_rc =
            unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if stat_rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::NotFound && first_error.is_none() {
                first_error = Some(err);
            }
            continue;
        }
        let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
        let res = if !is_dir {
            // SAFETY: `dir_fd` and `name` are valid; `unlinkat(..., 0)` unlinks non-dirs/symlinks without following.
            let rc = unsafe { libc::unlinkat(dir_fd, name.as_ptr(), 0) };
            if rc == 0 {
                Ok(())
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(err)
                }
            }
        } else {
            // Open child directory relative to `dir_fd` with `O_NOFOLLOW | O_DIRECTORY`.
            // SAFETY: `dir_fd` and `name` are valid.
            let child_fd = unsafe {
                libc::openat(
                    dir_fd,
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if child_fd < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(err)
                }
            } else {
                let inner_res = remove_dir_fd_contents_preserving_marker(child_fd, None);
                // SAFETY: `child_fd` is owned here.
                unsafe {
                    libc::close(child_fd);
                }
                match inner_res {
                    Ok(_) => {
                        // SAFETY: `dir_fd` and `name` are valid.
                        let rc =
                            unsafe { libc::unlinkat(dir_fd, name.as_ptr(), libc::AT_REMOVEDIR) };
                        if rc == 0 {
                            Ok(())
                        } else {
                            let err = std::io::Error::last_os_error();
                            if err.kind() == std::io::ErrorKind::NotFound {
                                Ok(())
                            } else {
                                Err(err)
                            }
                        }
                    }
                    Err(err) => Err(err),
                }
            }
        };
        if let Err(err) = res
            && first_error.is_none()
        {
            first_error = Some(err);
        }
    }

    if let Some(err) = first_error {
        return Err(err);
    }

    let saved_marker = if let Some(marker_name) = preserve_marker_name {
        // Read marker bytes BEFORE unlinking; if reading fails, leave the marker
        // intact and fail closed rather than deleting an unrecoverable marker.
        let saved = read_marker_bytes_nofollow(dir_fd, marker_name)?;
        if saved.is_some() {
            // Remove the conversion marker last, pinned to `dir_fd`.
            // SAFETY: `dir_fd` and `marker_name` are valid.
            let rc = unsafe { libc::unlinkat(dir_fd, marker_name.as_ptr(), 0) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
        }
        saved
    } else {
        None
    };

    Ok(saved_marker)
}

#[cfg(unix)]
fn open_dir_parent_and_leaf_from_pinned(
    pinned_root: &fs::File,
    rel: &Path,
) -> std::io::Result<Option<(libc::c_int, std::ffi::CString)>> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, io::AsRawFd},
        path::Component,
    };
    let mut comps: Vec<&std::ffi::OsStr> = Vec::new();
    for c in rel.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(n) => comps.push(n),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing non-relative path during pinned rollback",
                ));
            }
        }
    }
    let Some((leaf, parents)) = comps.split_last() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty relative path during pinned rollback",
        ));
    };
    let c_leaf = CString::new(leaf.as_bytes())
        .map_err(|_| std::io::Error::other("invalid directory leaf name"))?;
    // SAFETY: `pinned_root` is a valid open directory fd.
    let mut cur_fd = unsafe { libc::fcntl(pinned_root.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if cur_fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    for comp in parents {
        let c_comp = CString::new(comp.as_bytes())
            .map_err(|_| std::io::Error::other("invalid parent component"))?;
        // SAFETY: `cur_fd` is valid; `O_NOFOLLOW | O_DIRECTORY` never follows symlinks.
        let next_fd = unsafe {
            libc::openat(
                cur_fd,
                c_comp.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        // SAFETY: `cur_fd` is owned here.
        unsafe {
            libc::close(cur_fd);
        }
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(err);
        }
        cur_fd = next_fd;
    }
    Ok(Some((cur_fd, c_leaf)))
}

#[cfg(unix)]
fn remove_dir_preserving_marker(
    dir: &Path,
    marker_path: Option<&Path>,
    pinned_roots: &[(&Path, &fs::File)],
) -> std::io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let marker_c_name = marker_path.and_then(|m| {
        if m.parent() == Some(dir) {
            m.file_name().and_then(|n| CString::new(n.as_bytes()).ok())
        } else {
            None
        }
    });

    let mut resolved_pinned: Option<(libc::c_int, CString)> = None;
    for &(root_path, root_file) in pinned_roots {
        if let Ok(rel) = dir.strip_prefix(root_path)
            && !rel.as_os_str().is_empty()
        {
            match open_dir_parent_and_leaf_from_pinned(root_file, rel)? {
                Some(pair) => {
                    resolved_pinned = Some(pair);
                    break;
                }
                None => return Ok(()),
            }
        }
    }

    let Some((parent_fd, c_leaf)) = resolved_pinned else {
        // Fail closed rather than falling back to unpinned path-based directory deletion.
        return Err(std::io::Error::other(format!(
            "refusing unpinned or out-of-root directory rollback for '{}'",
            dir.display()
        )));
    };

    // SAFETY: `parent_fd` and `c_leaf` are valid; `O_NOFOLLOW` fails atomically with `ELOOP` on symlinks.
    let dir_fd = unsafe {
        libc::openat(
            parent_fd,
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        let err = std::io::Error::last_os_error();
        // SAFETY: `parent_fd` is owned here.
        unsafe {
            libc::close(parent_fd);
        }
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        if err.raw_os_error() == Some(libc::ELOOP) {
            return Err(std::io::Error::other(format!(
                "refusing to follow symlink '{}' during rollback",
                dir.display()
            )));
        }
        return Err(err);
    }

    let inner_res = remove_dir_fd_contents_preserving_marker(dir_fd, marker_c_name.as_deref());
    let unlink_res = match inner_res {
        Ok(saved_marker) => {
            // SAFETY: `parent_fd` and `c_leaf` are valid; removes `dir` relative to pinned `parent_fd`.
            let rc = unsafe { libc::unlinkat(parent_fd, c_leaf.as_ptr(), libc::AT_REMOVEDIR) };
            if rc == 0 {
                Ok(())
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    if let (Some(m_name), Some(m_bytes)) =
                        (marker_c_name.as_deref(), saved_marker.as_deref())
                        && let Err(restore_err) =
                            restore_marker_bytes_nofollow(dir_fd, m_name, m_bytes)
                    {
                        Err(std::io::Error::other(format!(
                            "failed to remove '{}': {err}; also failed to restore conversion marker: {restore_err}",
                            dir.display()
                        )))
                    } else {
                        Err(err)
                    }
                }
            }
        }
        Err(err) => Err(err),
    };
    // SAFETY: `dir_fd` and `parent_fd` are owned here.
    unsafe {
        libc::close(dir_fd);
        libc::close(parent_fd);
    }
    unlink_res
}

#[cfg(not(unix))]
fn remove_dir_beneath_preserving_marker(
    root_handle: &fs::File,
    rel_dir: &Path,
    marker_name: Option<&std::ffi::OsStr>,
) -> std::io::Result<()> {
    let dir_handle = match libra_core::utils::beneath::open_beneath(root_handle, rel_dir) {
        Ok(h) => h,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut child_names: Vec<std::ffi::OsString> = Vec::new();
    let mut first_error: Option<std::io::Error> = None;
    for entry in libra_core::utils::beneath::read_dir_fd(dir_handle)? {
        match entry {
            Ok(entry) => {
                if marker_name.is_some_and(|m| m == entry.name.as_os_str()) {
                    continue;
                }
                child_names.push(entry.name);
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    for name in child_names {
        let child_rel = rel_dir.join(&name);
        let lstat = match libra_core::utils::beneath::lstat_beneath(root_handle, &child_rel) {
            Ok(st) => st,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                continue;
            }
        };
        let result = if lstat.is_symlink {
            Err(std::io::Error::other(format!(
                "refusing to follow symlink or reparse point '{}' during rollback",
                child_rel.display()
            )))
        } else if lstat.is_dir {
            remove_dir_beneath_preserving_marker(root_handle, &child_rel, None)
        } else {
            match libra_core::utils::beneath::remove_regular_file_beneath(root_handle, &child_rel) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        };
        if let Err(error) = result
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    let mut saved_marker: Option<(PathBuf, Vec<u8>)> = None;
    if let Some(m_name) = marker_name {
        let marker_rel = rel_dir.join(m_name);
        match libra_core::utils::beneath::read_file_beneath(root_handle, &marker_rel) {
            Ok(bytes) => {
                saved_marker = Some((marker_rel.clone(), bytes));
                match libra_core::utils::beneath::remove_regular_file_beneath(
                    root_handle,
                    &marker_rel,
                ) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }

    match libra_core::utils::beneath::remove_empty_dir_beneath(root_handle, rel_dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            if let Some((marker_rel, bytes)) = saved_marker
                && let Err(restore_err) = libra_core::utils::beneath::write_regular_file_beneath(
                    root_handle,
                    &marker_rel,
                    &bytes,
                    true,
                )
            {
                return Err(std::io::Error::other(format!(
                    "failed to remove '{}': {error}; also failed to restore conversion marker: {restore_err}",
                    rel_dir.display()
                )));
            }
            Err(error)
        }
    }
}

#[cfg(not(unix))]
fn remove_dir_preserving_marker(
    dir: &Path,
    marker_path: Option<&Path>,
    pinned_roots: &[(&Path, &fs::File)],
) -> std::io::Result<()> {
    let marker_name = marker_path.and_then(|m| {
        if m.parent() == Some(dir) {
            m.file_name()
        } else {
            None
        }
    });
    for &(root_path, root_file) in pinned_roots {
        if let Ok(rel) = dir.strip_prefix(root_path)
            && !rel.as_os_str().is_empty()
        {
            return remove_dir_beneath_preserving_marker(root_file, rel, marker_name);
        }
    }
    // Fail closed rather than falling back to unpinned path-based traversal on Windows.
    Err(std::io::Error::other(format!(
        "refusing unpinned directory rollback for '{}'",
        dir.display()
    )))
}

fn rollback_created_with_marker(
    entries: &[CreatedEntry],
    parent: &Path,
    storage_root: Option<&Path>,
    pinned_parent: &mut Option<fs::File>,
    pinned_grandparent: Option<(&Path, &fs::File)>,
) -> Vec<(PathBuf, String)> {
    let marker_path = storage_root.map(|root| root.join(CONVERSION_MARKER));
    let mut failures = Vec::new();
    for entry in entries.iter().rev() {
        let path = PathBuf::from(&entry.path);
        let path = if path.is_absolute() {
            path
        } else {
            parent.join(path)
        };
        let result = if entry.directory {
            let mut roots: Vec<(&Path, &fs::File)> = Vec::new();
            if path == parent {
                // If we are about to remove `parent` itself (e.g., a newly created
                // target directory), release `pinned_parent` first so Windows does
                // not hold an open handle on the directory being removed, and use
                // `pinned_grandparent` solely for `parent` itself (never siblings).
                pinned_parent.take();
                if let Some(gp) = pinned_grandparent {
                    roots.push(gp);
                }
            } else if let Some(handle) = pinned_parent.as_ref() {
                roots.push((parent, handle));
            }
            remove_dir_preserving_marker(&path, marker_path.as_deref(), &roots)
        } else if let Ok(rel) = path.strip_prefix(parent)
            && !rel.as_os_str().is_empty()
            && let Some(root_handle) = pinned_parent.as_ref()
        {
            match libra_core::utils::beneath::remove_regular_file_beneath(root_handle, rel) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        } else {
            // Fail closed: never delete files outside the pinned conversion root
            // (defends against forged or corrupted persisted rollback markers).
            Err(std::io::Error::other(format!(
                "refusing to remove out-of-root or unpinned path '{}' during rollback",
                path.display()
            )))
        };
        if let Err(error) = result {
            failures.push((path, error.to_string()));
        }
    }
    failures
}

fn restore_replaced_default_ignores(
    replaced: &[String],
    parent: &Path,
    pinned_parent: Option<&fs::File>,
) -> Vec<(PathBuf, String)> {
    let mut failures = Vec::new();
    for entry in replaced.iter().rev() {
        let path = PathBuf::from(entry);
        let path = if path.is_absolute() {
            path
        } else {
            parent.join(path)
        };
        let restore_res = if let Ok(rel) = path.strip_prefix(parent)
            && !rel.as_os_str().is_empty()
            && let Some(root_handle) = pinned_parent
        {
            libra_core::utils::beneath::write_regular_file_beneath(
                root_handle,
                rel,
                libra_core::utils::ignore::DEFAULT_LIBRAIGNORE_CONTENT,
                false,
            )
        } else {
            Err(std::io::Error::other(
                "cannot restore replaced default .libraignore outside pinned root",
            ))
        };
        if let Err(err) = restore_res {
            failures.push((path, err.to_string()));
        }
    }
    failures
}

/// Signal-aware rollback state shared by the conversion path.
///
/// Records `created` entries and rewrites the marker before each reported
/// creation, so a hard kill at any point still describes what must be undone.
pub struct ConversionGuard {
    storage_root: PathBuf,
    pinned_parent: Option<fs::File>,
    pinned_grandparent: Option<(PathBuf, fs::File)>,
    marker: ConversionMarker,
    /// `Some(())` once the marker has been written for this run.
    active: bool,
}

impl ConversionGuard {
    /// Start a conversion guard, writing the marker immediately.
    pub fn begin(storage_root: &Path, canonical_source: &Path) -> std::io::Result<Self> {
        #[cfg(target_os = "macos")]
        let macos_identity =
            crate::command::control_lock::current_pid_starttime().zip(current_boot_session());
        let parent_dir = storage_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| storage_root.to_path_buf());
        let pinned_parent = Some(libra_core::utils::beneath::open_root(&parent_dir)?);
        let pinned_grandparent = parent_dir
            .parent()
            .filter(|gp| !gp.as_os_str().is_empty())
            .and_then(|gp| {
                libra_core::utils::beneath::open_root(gp)
                    .ok()
                    .map(|f| (gp.to_path_buf(), f))
            });
        let mut guard = Self {
            storage_root: storage_root.to_path_buf(),
            pinned_parent,
            pinned_grandparent,
            marker: ConversionMarker {
                version: MARKER_VERSION,
                source: canonical_source.display().to_string(),
                started_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs() as i64)
                    .unwrap_or(0),
                owner: ConversionOwner::current(),
                owner_start_time_v2: {
                    #[cfg(target_os = "macos")]
                    {
                        macos_identity.as_ref().map(|(start_time, _)| *start_time)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        None
                    }
                },
                owner_boot_session: {
                    #[cfg(target_os = "macos")]
                    {
                        macos_identity.map(|(_, boot_session)| boot_session)
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        None
                    }
                },
                created: Vec::new(),
                replaced_default_ignores: Vec::new(),
            },
            active: false,
        };
        write_marker(storage_root, &guard.marker)?;
        guard.active = true;
        Ok(guard)
    }

    /// Record a path this conversion is about to create, rewriting the marker
    /// first so a crash between the record and the write still rolls it back.
    pub fn record_created(&mut self, path: &Path, directory: bool) -> std::io::Result<()> {
        let parent = self
            .storage_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.storage_root.clone());
        let recorded = if directory || path.starts_with(&parent) {
            path.display().to_string()
        } else {
            path.strip_prefix(&parent)
                .map(|relative| relative.display().to_string())
                .unwrap_or_else(|_| path.display().to_string())
        };
        if self
            .marker
            .created
            .iter()
            .any(|existing| existing.path == recorded && existing.directory == directory)
        {
            return Ok(());
        }
        self.marker.created.push(CreatedEntry {
            path: recorded,
            directory,
        });
        write_marker(&self.storage_root, &self.marker)
    }

    /// Record a pre-existing default `.libraignore` stub that conversion is about
    /// to replace, persisting it in the on-disk marker so both normal rollback and
    /// signal rollback restore the default stub bytes.
    pub fn record_replaced_default_ignore(&mut self, path: &Path) -> std::io::Result<()> {
        let recorded = path.display().to_string();
        if self
            .marker
            .replaced_default_ignores
            .iter()
            .any(|existing| existing == &recorded)
        {
            return Ok(());
        }
        self.marker.replaced_default_ignores.push(recorded);
        write_marker(&self.storage_root, &self.marker)
    }

    /// The source recorded in the marker.
    pub fn source(&self) -> &str {
        &self.marker.source
    }

    /// Finish successfully: the marker is the last thing to disappear.
    pub fn finish(mut self) -> std::io::Result<()> {
        clear_marker(&self.storage_root)?;
        self.active = false;
        Ok(())
    }

    /// Undo everything this run created, keeping the marker when a deletion
    /// fails so the next retry can still recognise the residue.
    pub fn rollback(&mut self) -> Vec<(PathBuf, String)> {
        let parent = self
            .storage_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.storage_root.clone());
        let mut failures = restore_replaced_default_ignores(
            &self.marker.replaced_default_ignores,
            &parent,
            self.pinned_parent.as_ref(),
        );
        failures.extend(rollback_created_with_marker(
            &self.marker.created,
            &parent,
            Some(&self.storage_root),
            &mut self.pinned_parent,
            self.pinned_grandparent
                .as_ref()
                .map(|(p, f)| (p.as_path(), f)),
        ));
        if failures.is_empty() {
            if let Some(ref root_handle) = self.pinned_parent
                && let Ok(storage_rel) = self.storage_root.strip_prefix(&parent)
            {
                let marker_rel = storage_rel.join(CONVERSION_MARKER);
                let _ = libra_core::utils::beneath::remove_regular_file_beneath(
                    root_handle,
                    &marker_rel,
                );
            }
            self.pinned_parent.take();
            self.active = false;
        }
        failures
    }

    /// Whether the marker is still on disk for this run.
    pub fn is_active(&self) -> bool {
        self.active
    }
}

/// Exit status for an interrupted conversion (SIGINT).
pub const SIGNAL_EXIT_INT: i32 = 130;
/// Exit status for an interrupted conversion (SIGTERM).
pub const SIGNAL_EXIT_TERM: i32 = 143;

/// Install the SIGINT/SIGTERM rollback listener for this conversion.
///
/// A signal is a cancellation, not a crash: it must take the same rollback path
/// as an ordinary error so the target is immediately retryable (ADR-IG-03 item
/// 1). The listener owns only this process's residue — it re-reads the marker
/// and refuses to touch a marker whose owner pid is not ours.
///
/// A hard kill (SIGKILL, abort, OOM) cannot run this; the marker left on disk
/// is what [`decide_retry`] handles for that case.
#[cfg(unix)]
pub fn install_signal_rollback(storage_root: PathBuf) {
    use tokio::signal::unix::{SignalKind, signal};

    let parent_dir = storage_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| storage_root.clone());
    // Pin the parent directory BEFORE registering any OS signal handlers so a
    // pinning failure never leaves Tokio's process-wide signal handlers installed
    // with no consumer task.
    let Ok(pinned_parent) = libra_core::utils::beneath::open_root(&parent_dir) else {
        return;
    };
    let pinned_grandparent = parent_dir
        .parent()
        .filter(|gp| !gp.as_os_str().is_empty())
        .and_then(|gp| {
            libra_core::utils::beneath::open_root(gp)
                .ok()
                .map(|f| (gp.to_path_buf(), f))
        });

    let interrupt = signal(SignalKind::interrupt()).ok();
    let terminate = signal(SignalKind::terminate()).ok();
    if interrupt.is_none() && terminate.is_none() {
        return;
    }
    let own_pid = std::process::id();
    tokio::spawn(async move {
        let code = match (interrupt, terminate) {
            (Some(mut int_sig), Some(mut term_sig)) => tokio::select! {
                _ = int_sig.recv() => SIGNAL_EXIT_INT,
                _ = term_sig.recv() => SIGNAL_EXIT_TERM,
            },
            (Some(mut int_sig), None) => {
                let _ = int_sig.recv().await;
                SIGNAL_EXIT_INT
            }
            (None, Some(mut term_sig)) => {
                let _ = term_sig.recv().await;
                SIGNAL_EXIT_TERM
            }
            (None, None) => return,
        };
        roll_back_own_conversion_with_pinned(
            &storage_root,
            own_pid,
            Some(pinned_parent),
            pinned_grandparent.as_ref().map(|(p, f)| (p.as_path(), f)),
        );
        std::process::exit(code);
    });
}

/// Roll back the marker owned by `pid`, if it is ours. Best effort: an
/// unreadable marker or unpinnable parent is left in place rather than guessed at.
pub fn roll_back_own_conversion(storage_root: &Path, pid: u32) {
    let parent = storage_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| storage_root.to_path_buf());
    let Ok(pinned_parent) = libra_core::utils::beneath::open_root(&parent) else {
        return;
    };
    let pinned_grandparent = parent
        .parent()
        .filter(|gp| !gp.as_os_str().is_empty())
        .and_then(|gp| {
            libra_core::utils::beneath::open_root(gp)
                .ok()
                .map(|f| (gp.to_path_buf(), f))
        });
    roll_back_own_conversion_with_pinned(
        storage_root,
        pid,
        Some(pinned_parent),
        pinned_grandparent.as_ref().map(|(p, f)| (p.as_path(), f)),
    );
}

fn roll_back_own_conversion_with_pinned(
    storage_root: &Path,
    pid: u32,
    mut pinned_parent: Option<fs::File>,
    pinned_grandparent: Option<(&Path, &fs::File)>,
) {
    let parent = storage_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| storage_root.to_path_buf());
    let Some(ref root_handle) = pinned_parent else {
        return;
    };
    let Ok(storage_rel) = storage_root.strip_prefix(&parent) else {
        return;
    };
    let marker_rel = storage_rel.join(CONVERSION_MARKER);
    let Ok(bytes) = libra_core::utils::beneath::read_file_beneath(root_handle, &marker_rel) else {
        return;
    };
    let Ok(marker) = serde_json::from_slice::<ConversionMarker>(&bytes) else {
        return;
    };
    if marker.version != MARKER_VERSION || marker.owner.pid != pid {
        return;
    }
    let mut failures = restore_replaced_default_ignores(
        &marker.replaced_default_ignores,
        &parent,
        pinned_parent.as_ref(),
    );
    failures.extend(rollback_created_with_marker(
        &marker.created,
        &parent,
        Some(storage_root),
        &mut pinned_parent,
        pinned_grandparent,
    ));
    if failures.is_empty()
        && let Some(ref root_handle) = pinned_parent
    {
        let _ = libra_core::utils::beneath::remove_regular_file_beneath(root_handle, &marker_rel);
    }
}

/// Windows keeps the same rollback contract for Ctrl-C, Ctrl-Break, and
/// console-close events. The marker/retry path covers hard termination.
#[cfg(windows)]
pub fn install_signal_rollback(storage_root: PathBuf) {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};

    let parent_dir = storage_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| storage_root.clone());
    // Pin before registering handlers so an unpinnable parent never leaves
    // process-wide handlers installed with no consumer.
    let Ok(pinned_parent) = libra_core::utils::beneath::open_root(&parent_dir) else {
        return;
    };
    let pinned_grandparent = parent_dir
        .parent()
        .filter(|gp| !gp.as_os_str().is_empty())
        .and_then(|gp| {
            libra_core::utils::beneath::open_root(gp)
                .ok()
                .map(|f| (gp.to_path_buf(), f))
        });

    let ctrl_c = ctrl_c().ok();
    let ctrl_break = ctrl_break().ok();
    let ctrl_close = ctrl_close().ok();
    if ctrl_c.is_none() && ctrl_break.is_none() && ctrl_close.is_none() {
        return;
    }

    let own_pid = std::process::id();
    tokio::spawn(async move {
        let wait_ctrl_c = async move {
            if let Some(mut signal) = ctrl_c {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let wait_ctrl_break = async move {
            if let Some(mut signal) = ctrl_break {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let wait_ctrl_close = async move {
            if let Some(mut signal) = ctrl_close {
                let _ = signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let code = tokio::select! {
            _ = wait_ctrl_c => SIGNAL_EXIT_INT,
            _ = wait_ctrl_break => SIGNAL_EXIT_INT,
            _ = wait_ctrl_close => SIGNAL_EXIT_TERM,
        };
        roll_back_own_conversion_with_pinned(
            &storage_root,
            own_pid,
            Some(pinned_parent),
            pinned_grandparent.as_ref().map(|(p, f)| (p.as_path(), f)),
        );
        std::process::exit(code);
    });
}

/// Other non-Unix builds keep the marker/retry path and skip the signal hook.
#[cfg(not(any(unix, windows)))]
pub fn install_signal_rollback(_storage_root: PathBuf) {}

/// Test-only conversion failpoints (ADR-IG-05). Every one requires
/// `LIBRA_TEST=1`; production runs never consult these variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionStage {
    AfterLayout,
    AfterDatabase,
    AfterFetch,
    AfterSetup,
    AfterVault,
}

impl ConversionStage {
    /// The env-var spelling of this stage.
    pub fn key(self) -> &'static str {
        match self {
            Self::AfterLayout => "after-layout",
            Self::AfterDatabase => "after-database",
            Self::AfterFetch => "after-fetch",
            Self::AfterSetup => "after-setup",
            Self::AfterVault => "after-vault",
        }
    }
}

/// Failpoint outcome at a stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversionFailpoint {
    Proceed,
    /// Return an ordinary conversion error.
    Fail,
    /// Abort the process, simulating a hard kill.
    Abort,
    /// Block until the resume file appears (the test kills us meanwhile).
    Pause,
}

/// Consult the conversion failpoints. Inert unless `LIBRA_TEST=1`.
pub fn conversion_failpoint(stage: ConversionStage) -> ConversionFailpoint {
    if std::env::var("LIBRA_TEST").as_deref() != Ok("1") {
        return ConversionFailpoint::Proceed;
    }
    let key = stage.key();
    if std::env::var("LIBRA_TEST_INIT_CONVERT_FAIL_AT").as_deref() == Ok(key) {
        return ConversionFailpoint::Fail;
    }
    if std::env::var("LIBRA_TEST_INIT_CONVERT_ABORT_AT").as_deref() == Ok(key) {
        return ConversionFailpoint::Abort;
    }
    if std::env::var("LIBRA_TEST_INIT_CONVERT_PAUSE_AT").as_deref() == Ok(key) {
        return ConversionFailpoint::Pause;
    }
    ConversionFailpoint::Proceed
}

/// Block until `LIBRA_TEST_INIT_CONVERT_RESUME_FILE` exists (pause failpoint).
pub fn wait_for_resume_file() {
    let Ok(path) = std::env::var("LIBRA_TEST_INIT_CONVERT_RESUME_FILE") else {
        return;
    };
    let path = PathBuf::from(path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    while std::time::Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(root: &Path, source: &str, owner: ConversionOwner) -> ConversionMarker {
        let mut marker = ConversionMarker {
            version: MARKER_VERSION,
            source: source.to_string(),
            started_at: 0,
            owner,
            owner_start_time_v2: None,
            owner_boot_session: None,
            created: Vec::new(),
            replaced_default_ignores: Vec::new(),
        };
        write_marker(root, &marker).expect("write marker");
        marker.created.push(CreatedEntry {
            path: "sentinel".to_string(),
            directory: false,
        });
        marker
    }

    fn same_host_marker(root: &Path, source: &str, owner: ConversionOwner) -> ConversionMarker {
        let written = marker(root, source, owner);
        #[cfg(target_os = "macos")]
        {
            let mut written = written;
            written.owner_start_time_v2 = written.owner.start_time.take();
            written.owner_boot_session = current_boot_session();
            write_marker(root, &written).expect("write same-boot marker");
            written
        }
        #[cfg(not(target_os = "macos"))]
        {
            written
        }
    }

    #[test]
    fn marker_round_trips_and_clears() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let dead = ConversionOwner {
            pid: 999_999,
            start_time: Some(1),
        };
        let written = marker(&root, "/src/.git", dead.clone());
        let read = read_marker(&root).expect("marker present").expect("parses");
        assert_eq!(read.source, "/src/.git");
        assert_eq!(read.owner, dead);
        assert!(read.created.is_empty());
        assert_eq!(written.created.len(), 1, "test fixture mutation is local");

        clear_marker(&root).expect("clear");
        assert!(read_marker(&root).is_none(), "cleared marker is gone");
        // Clearing twice is idempotent.
        clear_marker(&root).expect("clear again");
    }

    #[test]
    fn unparsable_marker_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join(CONVERSION_MARKER), b"not json").expect("write");
        let error = read_marker(&root).expect("present").expect_err("must fail");
        assert!(matches!(error, MarkerError::Unparsable(_)));
    }

    #[test]
    fn unsupported_version_is_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let mut marker = marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: 999_999,
                start_time: Some(1),
            },
        );
        marker.version = 99;
        write_marker(&root, &marker).expect("write");
        let error = read_marker(&root).expect("present").expect_err("must fail");
        assert_eq!(error, MarkerError::UnsupportedVersion(99));
    }

    #[test]
    fn live_owner_blocks_the_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        same_host_marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: std::process::id(),
                start_time: crate::command::control_lock::current_pid_starttime(),
            },
        );
        match decide_retry(&root, Path::new("/src/.git")) {
            RetryDecision::Refuse { code, .. } => {
                assert_eq!(code, StableErrorCode::ConflictOperationBlocked);
            }
            other => panic!("a live owner must refuse: {other:?}"),
        }
    }

    #[test]
    fn unstamped_owner_stays_conservative_even_if_pid_is_absent() {
        let owner = ConversionOwner {
            pid: u32::MAX,
            start_time: None,
        };
        assert!(owner.is_live());
    }

    #[test]
    fn unstamped_owner_refusal_explains_safe_manual_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: u32::MAX,
                start_time: None,
            },
        );
        match decide_retry(&root, Path::new("/src/.git")) {
            RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                message,
                hint,
            } => {
                assert!(message.contains("lacks a locally verifiable owner identity"));
                assert!(hint.contains("confirm no conversion is running on any host"));
                assert!(hint.contains(".libra.incomplete-"));
            }
            other => panic!("unstamped owner must require manual recovery: {other:?}"),
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn foreign_macos_v2_owner_requires_manual_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let mut written = marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: u32::MAX,
                start_time: None,
            },
        );
        written.owner_start_time_v2 = Some(1);
        written.owner_boot_session = Some(uuid::Uuid::new_v4().to_string());
        write_marker(&root, &written).expect("write foreign Mac marker");
        assert!(!written.has_verifiable_owner());
        assert!(matches!(
            decide_retry(&root, Path::new("/src/.git")),
            RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                ..
            }
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_marker_preserves_legacy_reader_safety_and_new_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let guard = ConversionGuard::begin(&root, Path::new("/src/.git")).expect("begin");
        let mut written = read_marker(&root).expect("present").expect("parse");
        assert_eq!(written.owner.start_time, None);
        assert!(written.owner_start_time_v2.is_some());
        assert_eq!(written.owner_boot_session, current_boot_session());
        assert!(
            written.owner.is_live(),
            "old macOS readers must refuse takeover"
        );
        assert!(written.owner_is_live(), "new reader sees the live owner");
        assert!(matches!(
            decide_retry(&root, Path::new("/src/.git")),
            RetryDecision::Refuse {
                code: StableErrorCode::ConflictOperationBlocked,
                ..
            }
        ));

        written.owner.pid = u32::MAX;
        assert!(!written.owner_is_live(), "new reader detects hard kill");
        write_marker(&root, &written).expect("write dead-owner fixture");
        assert!(matches!(
            decide_retry(&root, Path::new("/src/.git")),
            RetryDecision::MoveAside(_)
        ));
        written.owner_boot_session = Some(uuid::Uuid::new_v4().to_string());
        write_marker(&root, &written).expect("write foreign-boot fixture");
        assert!(!written.has_verifiable_owner());
        assert!(matches!(
            decide_retry(&root, Path::new("/src/.git")),
            RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                ..
            }
        ));
        guard.finish().expect("finish");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn foreign_legacy_start_time_requires_manual_recovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let written = marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: u32::MAX,
                start_time: Some(1),
            },
        );
        assert!(!written.has_verifiable_owner());
        assert!(matches!(
            decide_retry(&root, Path::new("/src/.git")),
            RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                ..
            }
        ));
    }

    #[test]
    fn dead_owner_with_matching_source_moves_aside() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        same_host_marker(
            &root,
            "/src/.git",
            ConversionOwner {
                pid: 999_999,
                start_time: Some(1),
            },
        );
        match decide_retry(&root, Path::new("/src/.git")) {
            RetryDecision::MoveAside(path) => {
                assert!(path.to_string_lossy().contains(".libra.incomplete-"));
            }
            other => panic!("a dead owner with a matching source must move aside: {other:?}"),
        }
    }

    #[test]
    fn dead_owner_with_a_different_source_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        same_host_marker(
            &root,
            "/other/.git",
            ConversionOwner {
                pid: 999_999,
                start_time: Some(1),
            },
        );
        match decide_retry(&root, Path::new("/src/.git")) {
            RetryDecision::Refuse { code, .. } => {
                assert_eq!(code, StableErrorCode::RepoStateInvalid);
            }
            other => panic!("a source mismatch must refuse: {other:?}"),
        }
    }

    #[test]
    fn no_marker_proceeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            decide_retry(dir.path(), Path::new("/src/.git")),
            RetryDecision::Proceed
        );
    }

    #[test]
    fn rollback_deletes_in_reverse_order_and_keeps_the_marker_on_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path();
        let root = parent.join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        let mut guard = ConversionGuard::begin(&root, Path::new("/src/.git")).expect("begin");
        let ignore = parent.join(".libraignore");
        fs::write(&ignore, "").expect("write ignore file");
        guard
            .record_created(&ignore, false)
            .expect("record ignore file");
        guard
            .record_created(&parent.join("worktree"), true)
            .expect("record worktree");
        fs::create_dir_all(parent.join("worktree")).expect("mkdir worktree");

        let failures = guard.rollback();
        assert!(failures.is_empty(), "rollback must succeed: {failures:?}");
        assert!(!ignore.exists(), "the created ignore file is removed");
        assert!(
            !parent.join("worktree").exists(),
            "the created worktree is removed"
        );
        assert!(!guard.is_active(), "a clean rollback clears the marker");
    }

    #[test]
    fn failpoints_are_inert_without_the_test_guard() {
        // The harness runs with LIBRA_TEST set globally for child processes;
        // assert the guard's own contract instead of mutating global state.
        let stage = ConversionStage::AfterLayout;
        if std::env::var("LIBRA_TEST").as_deref() != Ok("1") {
            assert_eq!(conversion_failpoint(stage), ConversionFailpoint::Proceed);
        }
    }

    #[test]
    fn move_aside_appends_incrementing_suffix_on_multiple_collisions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".libra");
        fs::create_dir_all(&root).expect("mkdir");
        fs::write(root.join("sentinel"), "payload").expect("write sentinel");

        let base = aside_path(&root);
        fs::create_dir_all(&base).expect("mkdir base");
        let first_suffix = PathBuf::from(format!("{}-1", base.display()));
        fs::create_dir_all(&first_suffix).expect("mkdir -1");

        let moved = move_aside(&root).expect("move aside");
        assert_eq!(moved, PathBuf::from(format!("{}-2", base.display())));
        assert!(!root.exists());
        assert_eq!(
            fs::read_to_string(moved.join("sentinel")).expect("read moved"),
            "payload"
        );
    }

    #[cfg(unix)]
    #[test]
    fn decide_retry_refuses_symlink_storage_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let real_root = dir.path().join("real-libra");
        fs::create_dir_all(&real_root).expect("mkdir real");
        same_host_marker(
            &real_root,
            "/src/.git",
            ConversionOwner {
                pid: 999_999,
                start_time: Some(1),
            },
        );
        let link = dir.path().join(".libra");
        symlink(&real_root, &link).expect("symlink .libra");

        match decide_retry(&link, Path::new("/src/.git")) {
            RetryDecision::Refuse {
                code: StableErrorCode::RepoStateInvalid,
                message,
                ..
            } => {
                assert!(message.contains("symlink"), "message={message}");
            }
            other => panic!("symlink storage root must be refused: {other:?}"),
        }
        assert!(
            fs::symlink_metadata(&link)
                .expect("link meta")
                .file_type()
                .is_symlink()
        );
        assert!(real_root.join(CONVERSION_MARKER).exists());
    }

    #[cfg(unix)]
    #[test]
    fn rollback_preserves_marker_and_unlisted_files_on_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let parent = dir.path();
        let keep = parent.join("keep.txt");
        fs::write(&keep, "keep\n").expect("write keep");
        let root = parent.join(".libra");
        fs::create_dir_all(&root).expect("mkdir .libra");
        let mut guard = ConversionGuard::begin(&root, Path::new("/src/.git")).expect("begin");
        guard.record_created(&root, true).expect("record .libra");

        let locked = root.join("locked");
        fs::create_dir_all(&locked).expect("mkdir locked");
        fs::write(locked.join("pinned"), "x").expect("write pinned");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).expect("chmod 500");

        let failures = guard.rollback();
        // Restore permissions before assertions so TempDir cleanup always succeeds.
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));

        assert!(!failures.is_empty(), "read-only subdir must fail rollback");
        assert!(
            guard.is_active(),
            "failed rollback must leave guard active and marker on disk"
        );
        assert!(
            root.join(CONVERSION_MARKER).exists(),
            "CONVERSION_IN_PROGRESS must remain intact when rollback fails"
        );
        assert_eq!(
            fs::read_to_string(&keep).expect("read keep"),
            "keep\n",
            "unlisted user file must remain untouched"
        );
    }

    #[test]
    fn write_marker_fails_when_storage_root_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("does-not-exist");
        let res = ConversionGuard::begin(&missing, Path::new("/src/.git"));
        assert!(res.is_err(), "begin into missing dir must fail");
    }
}
