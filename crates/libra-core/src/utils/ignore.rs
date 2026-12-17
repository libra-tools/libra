//! Ignore handling utilities defining policies for .libraignore, index-aware filtering, and helpers to test whether paths are ignored.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use git_internal::internal::index::Index;
use walkdir::WalkDir;

use super::util;

mod bounded;
pub(crate) use bounded::BoundedIgnoreWalk;

const LIBRAIGNORE_FILE: &str = ".libraignore";
const GITIGNORE_FILE: &str = ".gitignore";
pub const DEFAULT_LIBRAIGNORE_CONTENT: &[u8] = b"# Libra ignore file
# Uses gitignore-compatible patterns.
# Add generated files and local-only paths below.
";

/// File-system errors raised while creating or converting ignore files.
#[derive(thiserror::Error, Debug)]
pub enum IgnoreFileError {
    #[error("failed to read ignore file '{path}': {source}")]
    Read { path: PathBuf, source: io::Error },

    #[error("failed to create parent directory '{path}' for ignore file '{target}': {source}")]
    CreateDirectory {
        path: PathBuf,
        target: PathBuf,
        source: io::Error,
    },

    #[error("failed to write ignore file '{path}': {source}")]
    Write { path: PathBuf, source: io::Error },

    #[error("failed to scan ignore files under '{path}': {source}")]
    Walk { path: PathBuf, source: io::Error },

    #[error("failed to resolve ignore file path '{path}' relative to '{root}': {message}")]
    RelativePath {
        root: PathBuf,
        path: PathBuf,
        message: String,
    },
}

impl IgnoreFileError {
    pub fn is_write(&self) -> bool {
        matches!(self, Self::CreateDirectory { .. } | Self::Write { .. })
    }

    pub fn recovery_hint(&self) -> &'static str {
        match self {
            Self::Read { .. } | Self::Write { .. } => {
                "check .gitignore/.libraignore permissions and retry."
            }
            Self::CreateDirectory { .. } => {
                "check parent directory permissions for .libraignore and retry."
            }
            Self::Walk { .. } => "check source repository permissions and retry.",
            Self::RelativePath { .. } => {
                "ensure the source ignore file is inside the repository being converted."
            }
        }
    }
}

/// Describes how commands should treat entries matched by `.libraignore`.
/// - `Respect`: honor ignore rules for untracked files but always keep tracked ones.
/// - `IncludeIgnored`: disable ignore filtering entirely, used by `add --force` and similar flows.
/// - `OnlyIgnored`: surface only the ignored set, used by `status --ignored` flows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IgnorePolicy {
    Respect,
    IncludeIgnored,
    OnlyIgnored,
}

/// Summary returned by [`convert_gitignore_files_to_libraignore`].
pub struct IgnoreConversionSummary {
    /// Worktree-relative paths of `.libraignore` files that were newly written
    /// (either created from scratch or updated from the default stub).
    pub converted: Vec<PathBuf>,
    /// Non-fatal messages for locations where a user-owned `.libraignore` was
    /// already present and was left unchanged.
    pub warnings: Vec<String>,
}

/// Copies every `.gitignore` under `source_root` to a sibling `.libraignore` under `target_root`.
///
/// Kind of mutation performed on a `.libraignore` target during `.gitignore` conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreMutationKind {
    /// A brand-new `.libraignore` file was exclusively created by this conversion.
    Created,
    /// A pre-existing generated default `.libraignore` stub was atomically replaced.
    ReplacedDefaultStub,
}

/// Existing generated default `.libraignore` files are replaced; existing user-owned
/// `.libraignore` files are preserved and reported as non-fatal warnings.
/// Returns an [`IgnoreConversionSummary`] with the paths of newly written files and any warnings.
pub fn convert_gitignore_files_to_libraignore(
    source_root: &Path,
    target_root: &Path,
) -> Result<IgnoreConversionSummary, IgnoreFileError> {
    convert_gitignore_files_to_libraignore_with_hook(source_root, target_root, |_, _| Ok(()))
}

/// Like [`convert_gitignore_files_to_libraignore`], invoking `on_mutated`
/// immediately after exclusive creation (before writing bytes) or before
/// atomically replacing a default `.libraignore` stub, so callers can track
/// rollback ownership cleanly without pre-recording races.
pub fn convert_gitignore_files_to_libraignore_with_hook<F>(
    source_root: &Path,
    target_root: &Path,
    mut on_mutated: F,
) -> Result<IgnoreConversionSummary, IgnoreFileError>
where
    F: FnMut(&Path, IgnoreMutationKind) -> Result<(), IgnoreFileError>,
{
    let mut converted = Vec::new();
    let mut warnings = Vec::new();
    let mut pinned_target_root: Option<fs::File> = None;
    for entry in WalkDir::new(source_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| should_visit_ignore_entry(entry.path(), source_root))
    {
        let entry = entry.map_err(|error| walkdir_error(source_root, error))?;
        if !entry.file_type().is_file() || entry.file_name() != OsStr::new(GITIGNORE_FILE) {
            continue;
        }

        let relative = entry.path().strip_prefix(source_root).map_err(|error| {
            IgnoreFileError::RelativePath {
                root: source_root.to_path_buf(),
                path: entry.path().to_path_buf(),
                message: error.to_string(),
            }
        })?;
        let target_rel = relative.with_file_name(LIBRAIGNORE_FILE);
        let target = target_root.join(&target_rel);
        let root_handle = match pinned_target_root.as_ref() {
            Some(handle) => handle,
            None => {
                let opened = crate::utils::beneath::open_root(target_root).map_err(|source| {
                    IgnoreFileError::CreateDirectory {
                        path: target_root.to_path_buf(),
                        target: target.clone(),
                        source,
                    }
                })?;
                pinned_target_root = Some(opened);
                pinned_target_root
                    .as_ref()
                    .ok_or_else(|| IgnoreFileError::CreateDirectory {
                        path: target_root.to_path_buf(),
                        target: target.clone(),
                        source: std::io::Error::other("failed to pin target root"),
                    })?
            }
        };
        if copy_gitignore_to_libraignore_beneath(
            entry.path(),
            root_handle,
            target_root,
            &target_rel,
            &target,
            &mut warnings,
            &mut on_mutated,
        )? {
            // Record the path relative to the target root for display purposes.
            let display_path = target
                .strip_prefix(target_root)
                .unwrap_or(&target)
                .to_path_buf();
            converted.push(display_path);
        }
    }
    Ok(IgnoreConversionSummary {
        converted,
        warnings,
    })
}

/// Descend from `target_root_handle` through `rel_parent` without following any
/// symlinks, creating missing directories along the way.
#[cfg(unix)]
fn open_or_create_parent_dir_beneath(
    target_root_handle: &fs::File,
    target_root: &Path,
    rel_parent: &Path,
    target: &Path,
) -> Result<fs::File, IgnoreFileError> {
    use std::{
        ffi::CString,
        os::unix::{
            ffi::OsStrExt,
            io::{AsRawFd, FromRawFd},
        },
        path::Component,
    };

    let dup_fd = unsafe { libc::fcntl(target_root_handle.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(IgnoreFileError::CreateDirectory {
            path: target_root.to_path_buf(),
            target: target.to_path_buf(),
            source: std::io::Error::last_os_error(),
        });
    }
    // SAFETY: `dup_fd` is newly duplicated and uniquely owned here.
    let mut cur_dir = unsafe { fs::File::from_raw_fd(dup_fd) };
    let mut walked = target_root.to_path_buf();

    for comp in rel_parent.components() {
        let name = match comp {
            Component::CurDir => continue,
            Component::Normal(n) => n,
            _ => {
                return Err(IgnoreFileError::CreateDirectory {
                    path: walked,
                    target: target.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing non-relative path component during .libraignore conversion",
                    ),
                });
            }
        };
        walked.push(name);
        let c_name =
            CString::new(name.as_bytes()).map_err(|_| IgnoreFileError::CreateDirectory {
                path: walked.clone(),
                target: target.to_path_buf(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid path component",
                ),
            })?;
        // SAFETY: `cur_dir` is a valid open directory fd; `O_NOFOLLOW | O_DIRECTORY` refuses symlinks.
        let mut next_fd = unsafe {
            libc::openat(
                cur_dir.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::NotFound {
                // SAFETY: `cur_dir` and `c_name` are valid.
                let mk_rc = unsafe { libc::mkdirat(cur_dir.as_raw_fd(), c_name.as_ptr(), 0o777) };
                if mk_rc != 0 {
                    let mk_err = std::io::Error::last_os_error();
                    if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(IgnoreFileError::CreateDirectory {
                            path: walked,
                            target: target.to_path_buf(),
                            source: mk_err,
                        });
                    }
                }
                // SAFETY: reopen newly created directory with `O_NOFOLLOW | O_DIRECTORY`.
                next_fd = unsafe {
                    libc::openat(
                        cur_dir.as_raw_fd(),
                        c_name.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if next_fd < 0 {
                    return Err(IgnoreFileError::CreateDirectory {
                        path: walked,
                        target: target.to_path_buf(),
                        source: std::io::Error::last_os_error(),
                    });
                }
            } else {
                return Err(IgnoreFileError::CreateDirectory {
                    path: walked,
                    target: target.to_path_buf(),
                    source: err,
                });
            }
        }
        // SAFETY: `next_fd` was just returned by `openat` and is uniquely owned here.
        cur_dir = unsafe { fs::File::from_raw_fd(next_fd) };
    }
    Ok(cur_dir)
}

#[cfg(not(unix))]
fn ensure_parent_dir_beneath(
    target_root_handle: &fs::File,
    target_root: &Path,
    rel_parent: &Path,
    target: &Path,
) -> Result<(), IgnoreFileError> {
    use std::path::Component;
    let mut walked_rel = PathBuf::new();
    let mut walked_abs = target_root.to_path_buf();
    for comp in rel_parent.components() {
        let name = match comp {
            Component::CurDir => continue,
            Component::Normal(n) => n,
            _ => {
                return Err(IgnoreFileError::CreateDirectory {
                    path: walked_abs,
                    target: target.to_path_buf(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing non-relative path component during .libraignore conversion",
                    ),
                });
            }
        };
        walked_rel.push(name);
        walked_abs.push(name);
        match crate::utils::beneath::open_beneath(target_root_handle, &walked_rel) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&walked_abs).map_err(|source| IgnoreFileError::CreateDirectory {
                    path: walked_abs.clone(),
                    target: target.to_path_buf(),
                    source,
                })?;
                // Re-verify the newly created directory is genuinely beneath the pinned root
                // and not a reparse point / symlink swapped in concurrently.
                crate::utils::beneath::open_beneath(target_root_handle, &walked_rel).map_err(
                    |source| IgnoreFileError::CreateDirectory {
                        path: walked_abs.clone(),
                        target: target.to_path_buf(),
                        source,
                    },
                )?;
            }
            Err(source) => {
                return Err(IgnoreFileError::CreateDirectory {
                    path: walked_abs,
                    target: target.to_path_buf(),
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Copy one `.gitignore` to a sibling `.libraignore` beneath a pinned `target_root`.
///
/// Refuses symlinked ancestor directories and symlink targets (including dangling
/// symlinks), creates absent targets exclusively without following symlinks, and
/// invokes `on_mutated` **immediately after exclusive creation and before writing
/// bytes** (or before atomically replacing a default stub) so rollback ownership
/// is always recorded.
fn copy_gitignore_to_libraignore_beneath<F>(
    source: &Path,
    target_root_handle: &fs::File,
    target_root: &Path,
    target_rel: &Path,
    target: &Path,
    warnings: &mut Vec<String>,
    on_mutated: &mut F,
) -> Result<bool, IgnoreFileError>
where
    F: FnMut(&Path, IgnoreMutationKind) -> Result<(), IgnoreFileError>,
{
    let source_content = fs::read(source).map_err(|read_error| IgnoreFileError::Read {
        path: source.to_path_buf(),
        source: read_error,
    })?;

    let rel_parent = target_rel.parent().unwrap_or_else(|| Path::new(""));

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            io::Write,
            os::unix::io::{AsRawFd, FromRawFd},
        };
        let parent_dir =
            open_or_create_parent_dir_beneath(target_root_handle, target_root, rel_parent, target)?;
        let c_leaf = CString::new(LIBRAIGNORE_FILE).map_err(|_| IgnoreFileError::Write {
            path: target.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"),
        })?;

        // Attempt exclusive, no-follow creation directly inside the pinned parent fd.
        // SAFETY: `parent_dir` is a valid open directory fd and `c_leaf` is a single component.
        let create_fd = unsafe {
            libc::openat(
                parent_dir.as_raw_fd(),
                c_leaf.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666,
            )
        };
        if create_fd >= 0 {
            // SAFETY: `create_fd` was just returned by `openat` and is uniquely owned here.
            let mut file = unsafe { fs::File::from_raw_fd(create_fd) };
            // Record rollback ownership IMMEDIATELY after exclusive creation, BEFORE writing bytes.
            on_mutated(target, IgnoreMutationKind::Created)?;
            file.write_all(&source_content)
                .map_err(|source| IgnoreFileError::Write {
                    path: target.to_path_buf(),
                    source,
                })?;
            return Ok(true);
        }
        let create_err = std::io::Error::last_os_error();
        if create_err.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(IgnoreFileError::Write {
                path: target.to_path_buf(),
                source: create_err,
            });
        }

        // Target already exists: atomically verify and conditionally replace
        // only if it is a single-link regular file whose contents still equal
        // `DEFAULT_LIBRAIGNORE_CONTENT` at commit time under an exclusive lock.
        let mut replace_hook_err: Option<IgnoreFileError> = None;
        let replace_res = crate::utils::beneath::replace_regular_file_if_matches_beneath(
            target_root_handle,
            target_rel,
            DEFAULT_LIBRAIGNORE_CONTENT,
            &source_content,
            || {
                if source_content != DEFAULT_LIBRAIGNORE_CONTENT
                    && let Err(err) = on_mutated(target, IgnoreMutationKind::ReplacedDefaultStub)
                {
                    replace_hook_err = Some(err);
                    return Err(std::io::Error::other("ignore mutation hook failed"));
                }
                Ok(())
            },
        );
        if let Some(err) = replace_hook_err {
            return Err(err);
        }
        match replace_res {
            Ok(None) => Ok(source_content != DEFAULT_LIBRAIGNORE_CONTENT),
            Ok(Some(existing)) => {
                if existing == source_content {
                    Ok(false)
                } else {
                    warnings.push(format!(
                        "kept existing .libraignore at '{}'; skipped converting '{}'",
                        target.display(),
                        source.display()
                    ));
                    Ok(false)
                }
            }
            Err(source) => Err(if source.raw_os_error() == Some(libc::ELOOP) {
                IgnoreFileError::Write {
                    path: target.to_path_buf(),
                    source: std::io::Error::other(format!(
                        "refusing to read or overwrite symlink .libraignore '{}'",
                        target.display()
                    )),
                }
            } else {
                IgnoreFileError::Read {
                    path: target.to_path_buf(),
                    source,
                }
            }),
        }
    }

    #[cfg(not(unix))]
    {
        ensure_parent_dir_beneath(target_root_handle, target_root, rel_parent, target)?;
        let mut hook_err: Option<IgnoreFileError> = None;
        let create_res = crate::utils::beneath::create_new_regular_file_beneath(
            target_root_handle,
            target_rel,
            &source_content,
            || {
                if let Err(err) = on_mutated(target, IgnoreMutationKind::Created) {
                    hook_err = Some(err);
                    return Err(std::io::Error::other("ignore mutation hook failed"));
                }
                Ok(())
            },
        );
        if let Some(err) = hook_err {
            return Err(err);
        }
        match create_res {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(IgnoreFileError::Write {
                    path: target.to_path_buf(),
                    source,
                });
            }
        }

        // Target already exists: atomically verify content and conditionally replace
        // only if it still equals `DEFAULT_LIBRAIGNORE_CONTENT` on the exact verified handle.
        let mut replace_hook_err: Option<IgnoreFileError> = None;
        let replace_res = crate::utils::beneath::replace_regular_file_if_matches_beneath(
            target_root_handle,
            target_rel,
            DEFAULT_LIBRAIGNORE_CONTENT,
            &source_content,
            || {
                if source_content != DEFAULT_LIBRAIGNORE_CONTENT
                    && let Err(err) = on_mutated(target, IgnoreMutationKind::ReplacedDefaultStub)
                {
                    replace_hook_err = Some(err);
                    return Err(std::io::Error::other("ignore mutation hook failed"));
                }
                Ok(())
            },
        );
        if let Some(err) = replace_hook_err {
            return Err(err);
        }
        match replace_res {
            Ok(None) => Ok(source_content != DEFAULT_LIBRAIGNORE_CONTENT),
            Ok(Some(existing)) => {
                if existing == source_content {
                    Ok(false)
                } else {
                    warnings.push(format!(
                        "kept existing .libraignore at '{}'; skipped converting '{}'",
                        target.display(),
                        source.display()
                    ));
                    Ok(false)
                }
            }
            Err(source) => Err(IgnoreFileError::Read {
                path: target.to_path_buf(),
                source,
            }),
        }
    }
}

#[cfg(test)]
fn create_new_libraignore_nofollow(target: &Path, content: &[u8]) -> Result<(), IgnoreFileError> {
    let target_root = target.parent().and_then(Path::parent).unwrap_or(target);
    let rel = target.strip_prefix(target_root).unwrap_or(target);
    let root_handle = crate::utils::beneath::open_root(target_root).map_err(|source| {
        IgnoreFileError::CreateDirectory {
            path: target_root.to_path_buf(),
            target: target.to_path_buf(),
            source,
        }
    })?;
    let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
    #[cfg(unix)]
    {
        let _parent =
            open_or_create_parent_dir_beneath(&root_handle, target_root, rel_parent, target)?;
        let _ = content;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        ensure_parent_dir_beneath(&root_handle, target_root, rel_parent, target)?;
        let _ = content;
        Ok(())
    }
}

fn should_visit_ignore_entry(path: &Path, root: &Path) -> bool {
    if path == root {
        return true;
    }
    let Some(name) = path.file_name() else {
        return true;
    };
    name != OsStr::new(".git") && name != OsStr::new(util::ROOT_DIR)
}

fn walkdir_error(root: &Path, error: walkdir::Error) -> IgnoreFileError {
    let message = error.to_string();
    let source = error
        .into_io_error()
        .unwrap_or_else(|| io::Error::other(message));
    IgnoreFileError::Walk {
        path: root.to_path_buf(),
        source,
    }
}

/// Returns `true` if the given workdir-relative `path` should be filtered out under `policy`.
/// The check is index-aware; tracked entries remain visible for `Respect`, are always included for
/// `IncludeIgnored`, and get filtered when `OnlyIgnored` is requested.
pub fn should_ignore(path: &Path, policy: IgnorePolicy, index: &Index) -> bool {
    let workdir = util::working_dir();
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();
    should_ignore_with_workdir(path, policy, index, &workdir, &layers)
}

/// Applies [`should_ignore`] over an iterator of workdir paths and returns the retained list.
pub fn filter_workdir_paths<I>(paths: I, policy: IgnorePolicy, index: &Index) -> Vec<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    let workdir = util::working_dir();
    // ONE snapshot for the whole walk (§C.4.1.1): captured here, immutable for
    // the duration, so a concurrent task re-pinning the request scope cannot
    // switch which worktree's exclusions this walk is applying halfway
    // through — and the per-path consult below costs no lock and no allocation.
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();
    paths
        .into_iter()
        .filter(|path| !should_ignore_with_workdir(path, policy, index, &workdir, &layers))
        .collect()
}

/// Worker that shares the ignore logic between direct calls and batched iterators.
fn should_ignore_with_workdir(
    path: &Path,
    policy: IgnorePolicy,
    index: &Index,
    workdir: &Path,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    match should_ignore_with_matcher(path, policy, index, layers, || {
        Ok::<_, std::convert::Infallible>(is_path_ignored_with_layers(path, workdir, layers))
    }) {
        Ok(ignored) => ignored,
        Err(infallible) => match infallible {},
    }
}

/// Apply index/layer policy once; callers choose the raw lookup's I/O boundary.
fn should_ignore_with_matcher<E>(
    path: &Path,
    policy: IgnorePolicy,
    index: &Index,
    layers: &crate::internal::layer::ExclusionSnapshot,
    matcher: impl FnOnce() -> Result<bool, E>,
) -> Result<bool, E> {
    let is_tracked = path_is_tracked_or_unknown_encoding(path, index);

    // lore.md 2.4: a materialized layer-overlay path is UN-NEGATABLY excluded
    // (highest precedence, above tracked/.libraignore/`!` negations) so a
    // purely-local overlay can never be swept into `status`/`add .`. This is
    // consulted for EVERY policy except IncludeIgnored (force-add), where the
    // `add` staging guard is the airtight backstop instead. Empty snapshot
    // (no layers) → no-op.
    if !matches!(policy, IgnorePolicy::IncludeIgnored)
        && !layers.is_empty()
        && let Some(key) = crate::internal::layer::normalize_key(path)
        && layers.is_owned(&key)
    {
        // Respect: the layer path is excluded from `status`/`add .` (un-negatable).
        // OnlyIgnored (the `clean -x` candidate scan): NOT a candidate — protect
        // the active local overlay from being deleted by `clean -x` (only a
        // re-apply could restore it).
        return Ok(matches!(policy, IgnorePolicy::Respect));
    }

    match policy {
        IgnorePolicy::Respect => {
            if is_tracked {
                return Ok(false);
            }
            matcher()
        }
        IgnorePolicy::IncludeIgnored => Ok(false),
        IgnorePolicy::OnlyIgnored => {
            if is_tracked {
                return Ok(true);
            }
            matcher().map(|ignored| !ignored)
        }
    }
}

fn path_is_tracked_or_unknown_encoding(path: &Path, index: &Index) -> bool {
    match crate::utils::index_path::key_from_path(path) {
        Some(key) => index.tracked(&key, 0),
        // The current index API is UTF-8 keyed. Preserve visibility for paths we cannot
        // look up instead of silently treating a possibly tracked path as untracked.
        None => true,
    }
}

/// Whether `path` matches an active ignore pattern, regardless of whether it is
/// tracked. Unlike `IgnorePolicy::OnlyIgnored` (which treats every tracked entry as
/// "ignored"), this reports the raw pattern match — used by `ls-files -i` so a
/// tracked file that matches an exclude pattern (`-i -c`) is surfaced correctly.
pub fn path_matches_ignore_pattern(path: &Path, workdir: &Path) -> bool {
    is_path_ignored(path, workdir)
}

fn is_path_ignored(path: &Path, workdir: &Path) -> bool {
    is_path_ignored_with_layers(
        path,
        workdir,
        &crate::internal::layer::ExclusionSnapshot::for_request(),
    )
}

/// [`is_path_ignored`] against an ALREADY-CAPTURED layer snapshot.
///
/// The walk's snapshot has to reach the bottom of the call chain: recapturing
/// here would re-read process-global state per path, which is exactly the
/// re-pin hazard capturing once was meant to close.
fn is_path_ignored_with_layers(
    path: &Path,
    workdir: &Path,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    util::check_gitignore_with_layers(workdir, &absolute, layers)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use git_internal::internal::index::Index;
    use tempfile::tempdir;

    use super::*;

    /// Scenario: a fresh repo with two `.gitignore` files (root + subdirectory).
    /// `convert_gitignore_files_to_libraignore` must create both `.libraignore`
    /// siblings and report them in `IgnoreConversionSummary::converted`.
    #[test]
    fn conversion_reports_newly_created_libraignore_files() {
        let repo = tempdir().unwrap();
        let root = repo.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        fs::write(sub.join(".gitignore"), "build/\n").unwrap();

        let summary = convert_gitignore_files_to_libraignore(root, root).unwrap();

        // Both files should be reported as converted (no pre-existing .libraignore).
        assert_eq!(summary.converted.len(), 2, "expected 2 converted paths");
        assert!(summary.warnings.is_empty(), "expected no warnings");

        // The created files should contain the source content.
        assert_eq!(fs::read(root.join(".libraignore")).unwrap(), b"*.tmp\n");
        assert_eq!(fs::read(sub.join(".libraignore")).unwrap(), b"build/\n");
    }

    /// Scenario: when a user-owned `.libraignore` already exists (content differs from
    /// the default stub AND from `.gitignore`), the conversion must skip it, emit a
    /// warning, and NOT include it in `converted`.
    #[test]
    fn conversion_preserves_user_owned_libraignore_and_warns() {
        let repo = tempdir().unwrap();
        let root = repo.path();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();
        // Write a user-owned .libraignore with different content.
        fs::write(root.join(".libraignore"), "custom_rule/\n").unwrap();

        let summary = convert_gitignore_files_to_libraignore(root, root).unwrap();

        assert!(
            summary.converted.is_empty(),
            "user-owned .libraignore must not be reported as converted"
        );
        assert_eq!(
            summary.warnings.len(),
            1,
            "expected one preservation warning"
        );
        // The original user content must be intact.
        assert_eq!(
            fs::read(root.join(".libraignore")).unwrap(),
            b"custom_rule/\n"
        );
    }

    #[test]
    fn write_libraignore_reports_parent_directory_creation_errors() {
        let repo = tempdir().unwrap();
        let parent = repo.path().join("not-a-directory");
        fs::write(&parent, "file").unwrap();
        let target = parent.join(".libraignore");

        let error = create_new_libraignore_nofollow(&target, b"ignored\n").unwrap_err();

        match error {
            IgnoreFileError::CreateDirectory {
                path,
                target: error_target,
                ..
            } => {
                assert_eq!(path, parent);
                assert_eq!(error_target, target);
            }
            other => panic!("expected CreateDirectory error, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(cwd, env)]
    fn non_utf8_paths_use_conservative_tracked_fallback() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let repo = tempdir().unwrap();
        let workdir = repo.path().to_path_buf();
        fs::write(workdir.join(".libraignore"), "*\n").unwrap();
        let non_utf8_path = PathBuf::from(OsString::from_vec(vec![b'i', 0xff, b'n']));
        let index = Index::new();

        assert!(
            !should_ignore_with_workdir(
                &non_utf8_path,
                IgnorePolicy::Respect,
                &index,
                &workdir,
                &Default::default(),
            ),
            "unknown-encoding paths should stay visible under Respect"
        );
        assert!(
            should_ignore_with_workdir(
                &non_utf8_path,
                IgnorePolicy::OnlyIgnored,
                &index,
                &workdir,
                &Default::default(),
            ),
            "unknown-encoding paths should be excluded from OnlyIgnored like tracked entries"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn should_ignore_resolves_tracked_subdir_path_with_native_separators() {
        use git_internal::{hash::ObjectHash, internal::index::IndexEntry};

        let repo = tempdir().unwrap();
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(repo.path());
        fs::write(repo.path().join(".libraignore"), "sub/\n").unwrap();

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "sub/tracked.txt".to_string(),
            ObjectHash::default(),
            0,
        ));
        assert!(index.tracked("sub/tracked.txt", 0));

        let tracked_native = PathBuf::from(r"sub\tracked.txt");
        assert!(
            !should_ignore(&tracked_native, IgnorePolicy::Respect, &index),
            "a tracked subdirectory file must remain visible despite the ignore rule"
        );
        assert!(
            should_ignore(
                &PathBuf::from(r"sub\untracked.txt"),
                IgnorePolicy::Respect,
                &index
            ),
            "an untracked sibling must still be ignored"
        );
        assert!(
            should_ignore(&tracked_native, IgnorePolicy::OnlyIgnored, &index),
            "OnlyIgnored keeps its existing tracked-entry semantics"
        );
    }
}
