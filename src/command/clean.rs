//! Implements `clean` to remove untracked files from the working tree.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::internal::index::Index;
use serde::Serialize;

use crate::utils::{
    error::{CliError, CliResult, StableErrorCode},
    ignore::IgnorePolicy,
    index_path,
    output::{OutputConfig, emit_json_data},
    path, path_case,
    pathspec::PathspecSet,
    util, worktree,
};

const CLEAN_EXAMPLES: &str = "\
EXAMPLES:
    libra clean -n                      Preview what would be removed (dry-run)
    libra clean -f                      Remove untracked files (files only)
    libra clean -fd                     Also remove untracked directories
    libra clean -fx                     Remove untracked files including ignored ones
    libra clean -fX                     Remove only ignored files
    libra clean -f -e '*.log'           Exclude a pattern (-e is short for --exclude)
    libra clean -f untracked.txt        Remove only files matching the pathspec
    libra clean -fd build/              Remove untracked paths under a directory pathspec
    libra clean -n --json               Structured JSON output for agents";

#[derive(Parser, Debug, Clone)]
#[command(after_help = CLEAN_EXAMPLES)]
pub struct CleanArgs {
    /// Show what would be removed without actually removing
    #[clap(short = 'n', long)]
    pub dry_run: bool,
    /// Force removal of untracked files (`-f -f` also removes nested repos with `-d`)
    #[clap(short, long, action = clap::ArgAction::Count)]
    pub force: u8,
    /// Remove untracked directories in addition to untracked files
    #[clap(short = 'd', long = "dir")]
    pub directories: bool,
    /// Remove all untracked files, including those in .gitignore/.libraignore
    #[clap(short = 'x')]
    pub ignored: bool,
    /// Remove only untracked files that are in .gitignore/.libraignore
    #[clap(short = 'X')]
    pub only_ignored: bool,
    /// Exclude files matching the given pattern (can be repeated)
    #[clap(short = 'e', long = "exclude", value_name = "pattern")]
    pub exclude: Vec<String>,
    /// Limit cleaning to paths matching the given pathspecs (shared engine:
    /// glob, `:(exclude)`, `:(top)`, `:(icase)`, `:(literal)`, `:(glob)`,
    /// subdirectory-relative semantics — same matcher as ls-files/status)
    #[clap(value_name = "pathspec")]
    pub pathspec: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CleanOutput {
    dry_run: bool,
    removed: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
enum CleanError {
    #[error("clean requires -f or -n (use -f to remove files, -n to dry-run)")]
    MissingMode,
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Config(String),
    #[error("failed to load index: {0}")]
    LoadIndex(String),
    #[error("{0}")]
    ScanUntracked(String),
    #[error("failed to resolve working directory: {0}")]
    ResolveWorkdir(String),
    #[error("failed to resolve path {path}: {detail}")]
    ResolvePath { path: String, detail: String },
    #[error("refusing to remove path outside workdir: {0}")]
    OutsideWorkdir(String),
    #[error("failed to remove {path}: {detail}")]
    RemoveFile { path: String, detail: String },
}

pub async fn execute(args: CleanArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Scans the working tree for untracked files.
/// - Removes matching files unless `--dry-run` is active.
/// - Renders removed or would-remove paths in human or JSON form.
///
/// # Errors
/// Returns [`CliError`] when the command is run outside a repository, candidate
/// paths cannot be resolved safely, a path escapes the worktree, or removal
/// fails.
pub async fn execute_safe(args: CleanArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    // PD-07: compile <pathspec>... through the shared engine (same matcher
    // semantics as ls-files/status, add/rm parity for write commands). The
    // compile happens before any filesystem work so invalid magic fails
    // closed, and the empty string stays rejected — under a full-tree
    // fallback it would silently widen the DELETION set.
    let pathspecs = if args.pathspec.is_empty() {
        None
    } else {
        if args.pathspec.iter().any(|raw| raw.is_empty()) {
            return Err(clean_cli_error(CleanError::InvalidArgs(
                "empty string is not a valid pathspec".to_string(),
            )));
        }
        let current_dir = std::env::current_dir()
            .map_err(|error| clean_cli_error(CleanError::ResolveWorkdir(error.to_string())))?;
        let workdir = util::working_dir();
        let ignore_case = crate::utils::path_case::effective_ignore_case()
            .await
            .map_err(|error| clean_cli_error(CleanError::ResolveWorkdir(error.to_string())))?;
        Some(
            PathspecSet::from_workdir_with_default_icase(
                &args.pathspec,
                &current_dir,
                &workdir,
                ignore_case,
            )
            .map_err(|error| {
                clean_cli_error(CleanError::InvalidArgs(error.to_string()))
                    .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob")
            })?,
        )
    };

    // lore.md 2.4 / §C.4.1.1 / §C.10: load THIS worktree's layer-exclusion
    // snapshot before enumerating anything, under the layer MUTATION LOCK held
    // across the deletion.
    //
    // Three separate hazards, all ending in a deleted overlay that only a
    // re-apply could restore: a fresh process that never refreshed sees an
    // EMPTY snapshot; a failed ownership read that resolves to an empty set
    // looks the same; and without the lock a concurrent `layer apply` can
    // record and materialize between the snapshot and the delete. So: strict
    // (fallible) refresh, and the lock spans snapshot-plus-delete.
    let layer_scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let _layer_lock =
        crate::internal::layer::layer_mutation_lock(&layer_scope).map_err(|error| {
            clean_cli_error(CleanError::ScanUntracked(format!(
                "cannot take this worktree's layer lock (refusing to delete without it): {error}"
            )))
        })?;
    crate::internal::layer::refresh_exclusion_snapshot_strict(&layer_scope)
        .await
        .map_err(|error| {
            clean_cli_error(CleanError::ScanUntracked(format!(
                "{error} — refusing to delete without knowing which paths layer overlays own"
            )))
        })?;

    let clean_output = run_clean(args, pathspecs).await.map_err(clean_cli_error)?;

    if output.is_json() {
        emit_json_data("clean", &clean_output, output)?;
    } else if !output.quiet {
        let workdir = util::working_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| workdir.clone());
        for path in &clean_output.removed {
            let display = format_clean_display_path(&workdir, &cwd, path);
            if clean_output.dry_run {
                println!("Would remove {display}");
            } else {
                println!("Removing {display}");
            }
        }
    }

    Ok(())
}

/// Format a worktree-relative clean candidate relative to `cwd`, using Git-style
/// `/` separators on Windows.
fn format_clean_display_path(workdir: &Path, cwd: &Path, path: &str) -> String {
    let workdir = util::normalize_path_for_comparison(workdir);
    let cwd = util::normalize_path_for_comparison(cwd);
    pathdiff::diff_paths(workdir.join(path), &cwd)
        .map(|relative| index_path::normalize(&relative.to_string_lossy()).into_owned())
        .unwrap_or_else(|| index_path::normalize(path).into_owned())
}

async fn run_clean(
    args: CleanArgs,
    pathspecs: Option<PathspecSet>,
) -> Result<CleanOutput, CleanError> {
    let require_force = match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "clean.requireForce",
    )
    .await
    {
        Ok(Some(value)) => {
            crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
                CleanError::Config(format!(
                    "bad boolean config value '{value}' for 'clean.requireforce'"
                ))
            })?
        }
        Ok(None) => true,
        Err(error) => return Err(CleanError::Config(error.to_string())),
    };
    if require_force && args.force == 0 && !args.dry_run {
        return Err(CleanError::MissingMode);
    }

    // Validate mutually exclusive flags
    if args.ignored && args.only_ignored {
        return Err(CleanError::InvalidArgs(
            "cannot use -x and -X together".to_string(),
        ));
    }

    let index_path = path::index();
    let index = match Index::load(&index_path) {
        Ok(index) => index,
        Err(e) => {
            if !index_path.exists() {
                Index::new()
            } else {
                return Err(CleanError::LoadIndex(e.to_string()));
            }
        }
    };

    // Determine the ignore policy based on flags
    let policy = if args.only_ignored {
        IgnorePolicy::OnlyIgnored
    } else if args.ignored {
        IgnorePolicy::IncludeIgnored
    } else {
        IgnorePolicy::Respect
    };

    let workdir_root = util::working_dir();
    let exclude_matcher = util::build_exclude_matcher(&workdir_root, &args.exclude)
        .map_err(CleanError::InvalidArgs)?;

    // ONE snapshot for this clean (§C.4.1.1), applied across both files and
    // directories in the single pruning walk below. lore.md 2.4: a materialized
    // layer overlay is protected from `clean` under EVERY policy — including
    // `-x` and `-X -e`, where the stake is deletion and only a re-apply could
    // restore the file.
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();

    // Without an explicit pathspec, Git confines `clean` to the current
    // directory and its descendants. Determine the walk root up front so we
    // never traverse sibling directories outside `cwd`.
    let cwd = std::env::current_dir().unwrap_or_else(|_| workdir_root.clone());
    let scan_root = if pathspecs.is_none() {
        // A canonicalized managed-worktree root may carry `\\?\` on Windows,
        // while the process cwd is spelled `D:\...`. Relativize normalized
        // forms so invoking `clean` in a subdirectory never falls back to the
        // entire repository root.
        let cwd_cmp = util::normalize_path_for_comparison(&cwd);
        let workdir_cmp = util::normalize_path_for_comparison(&workdir_root);
        match pathdiff::diff_paths(&cwd_cmp, &workdir_cmp) {
            Some(rel)
                if !rel.as_os_str().is_empty()
                    && !rel
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)) =>
            {
                workdir_root.join(rel)
            }
            _ => workdir_root.clone(),
        }
    } else {
        workdir_root.clone()
    };

    let scan = scan_clean_candidates(
        &workdir_root,
        &scan_root,
        &index,
        policy,
        exclude_matcher.as_ref(),
        &layers,
        args.force >= 2,
    )?;

    crate::utils::trace2::record_perf_data(
        "read_directory",
        "directories-visited",
        scan.directories_visited,
    );
    crate::utils::trace2::record_perf_data("read_directory", "paths-visited", scan.paths_visited);

    let mut untracked = scan.untracked_files;
    let untracked_dirs = scan.untracked_dirs;

    // If -d, also find untracked directories. When an explicit pathspec is
    // present, consolidate a directory only if the directory itself matches
    // the pathspec AND no candidate file or child directory beneath it is
    // excluded by the pathspec; otherwise leave individual matching files and
    // subdirectories so e.g. `clean -fd dir/file.txt` removes only `dir/file.txt`.
    if args.directories {
        let untracked_files_snapshot = pathspecs.is_some().then(|| untracked.clone());
        for dir in &untracked_dirs {
            // Skip the root directory (empty path)
            if dir.as_os_str().is_empty() {
                continue;
            }
            if let Some(ps) = &pathspecs {
                let dir_selected = ps.matches_path(dir)
                    && !untracked_files_snapshot
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .any(|f| f.starts_with(dir) && !ps.matches_path(f))
                    && !untracked_dirs
                        .iter()
                        .any(|sub| sub != dir && sub.starts_with(dir) && !ps.matches_path(sub));
                if !dir_selected {
                    continue;
                }
            }
            // Remove any files that are inside this directory from the untracked list
            // since the directory itself will be removed
            untracked.retain(|p| !p.starts_with(dir));
            // Add the directory if it's not already covered by a parent directory
            if !untracked.iter().any(|p| dir.starts_with(p)) {
                untracked.push(dir.clone());
            }
        }
    }

    // Without `-d` and without an explicit pathspec, Git does not descend
    // into untracked directories. An explicit pathspec lifts that restriction.
    if !args.directories && pathspecs.is_none() {
        untracked.retain(|path| {
            !untracked_dirs
                .iter()
                .any(|dir| !dir.as_os_str().is_empty() && path.starts_with(dir))
        });
    }

    // Without an explicit pathspec, keep candidates confined to `cwd`.
    if pathspecs.is_none()
        && let Some(cwd_rel) = pathdiff::diff_paths(&cwd, &workdir_root)
        && !cwd_rel.as_os_str().is_empty()
    {
        untracked.retain(|path| path.starts_with(&cwd_rel));
    }

    // PD-07: apply <pathspec>... limiting through the shared engine. The
    // SAME filtered list feeds both the -n preview and the -f deletion pass
    // below, so the preview set is definitionally the deletion set; a
    // pathspec (including `:(exclude)` magic) can only NARROW the
    // untracked-only candidate list built above, never widen it.
    if let Some(pathspecs) = &pathspecs {
        untracked.retain(|path| pathspecs.matches_path(path));
    }

    if untracked.is_empty() {
        return Ok(CleanOutput {
            dry_run: args.dry_run,
            removed: Vec::new(),
        });
    }

    if args.dry_run {
        return Ok(CleanOutput {
            dry_run: true,
            removed: untracked
                .iter()
                .map(|path| index_path::normalize(&path.to_string_lossy()).into_owned())
                .collect(),
        });
    }

    let workdir =
        fs::canonicalize(&workdir_root).map_err(|e| CleanError::ResolveWorkdir(e.to_string()))?;
    #[cfg(unix)]
    let workdir_fd = open_workdir_fd_unix(&workdir)?;
    let mut removed = Vec::new();
    for path in untracked {
        let was_removed = remove_clean_candidate(
            &workdir,
            #[cfg(unix)]
            &workdir_fd,
            &path,
            args.directories,
        )?;
        if was_removed {
            removed.push(index_path::normalize(&path.to_string_lossy()).into_owned());
        }
    }
    Ok(CleanOutput {
        dry_run: false,
        removed,
    })
}

/// Remove a single worktree-relative candidate path without following symlinks
/// along any parent component or at the leaf, returning `Ok(true)` if removed
/// and `Ok(false)` if it no longer existed.
#[doc(hidden)]
pub fn remove_clean_candidate_pinned(
    workdir: &Path,
    relative: &Path,
    allow_directories: bool,
) -> CliResult<bool> {
    let canonical_workdir = fs::canonicalize(workdir)
        .map_err(|e| clean_cli_error(CleanError::ResolveWorkdir(e.to_string())))?;
    #[cfg(unix)]
    let workdir_fd = open_workdir_fd_unix(&canonical_workdir).map_err(clean_cli_error)?;
    remove_clean_candidate(
        &canonical_workdir,
        #[cfg(unix)]
        &workdir_fd,
        relative,
        allow_directories,
    )
    .map_err(clean_cli_error)
}

#[cfg(unix)]
fn open_workdir_fd_unix(workdir: &Path) -> Result<std::os::fd::OwnedFd, CleanError> {
    use std::{
        ffi::CString,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
    };

    let c_path = CString::new(workdir.as_os_str().as_bytes()).map_err(|_| {
        CleanError::ResolveWorkdir("working directory path contains NUL byte".to_string())
    })?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `c_path` is a valid NUL-terminated path string.
    let raw = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw < 0 {
        return Err(CleanError::ResolveWorkdir(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    // SAFETY: `raw >= 0` is a fresh directory descriptor owned exclusively here.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) })
}

fn validate_relative_clean_components<'a>(
    workdir: &Path,
    relative: &'a Path,
) -> Result<(Vec<&'a OsStr>, &'a OsStr), CleanError> {
    let mut components: Vec<&'a OsStr> = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(seg) => components.push(seg),
            _ => {
                return Err(CleanError::OutsideWorkdir(
                    workdir.join(relative).display().to_string(),
                ));
            }
        }
    }
    let Some((leaf, parents)) = components.split_last() else {
        return Err(CleanError::OutsideWorkdir(
            workdir.join(relative).display().to_string(),
        ));
    };
    Ok((parents.to_vec(), *leaf))
}

fn remove_clean_candidate(
    workdir: &Path,
    #[cfg(unix)] workdir_fd: &std::os::fd::OwnedFd,
    relative: &Path,
    allow_directories: bool,
) -> Result<bool, CleanError> {
    let (parents, leaf) = validate_relative_clean_components(workdir, relative)?;
    #[cfg(unix)]
    {
        remove_clean_candidate_unix(
            workdir,
            workdir_fd,
            relative,
            &parents,
            leaf,
            allow_directories,
        )
    }
    #[cfg(not(unix))]
    {
        remove_clean_candidate_non_unix(workdir, relative, &parents, leaf, allow_directories)
    }
}

#[cfg(unix)]
fn remove_clean_candidate_unix(
    workdir: &Path,
    workdir_fd: &std::os::fd::OwnedFd,
    relative: &Path,
    parents: &[&OsStr],
    leaf: &OsStr,
    allow_directories: bool,
) -> Result<bool, CleanError> {
    use std::{
        ffi::CString,
        io,
        os::{
            fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };

    enum DirHandle<'a> {
        Borrowed(BorrowedFd<'a>),
        Owned(OwnedFd),
    }

    impl DirHandle<'_> {
        fn as_raw_fd(&self) -> std::os::fd::RawFd {
            match self {
                Self::Borrowed(fd) => fd.as_raw_fd(),
                Self::Owned(fd) => fd.as_raw_fd(),
            }
        }
    }

    let display_path = workdir.join(relative);
    let mut current = DirHandle::Borrowed(workdir_fd.as_fd());
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    for seg in parents {
        let c_seg = CString::new(seg.as_bytes())
            .map_err(|_| CleanError::OutsideWorkdir(display_path.display().to_string()))?;
        // SAFETY: `current` is a valid pinned directory descriptor and `c_seg` is NUL-terminated.
        let next_raw = unsafe { libc::openat(current.as_raw_fd(), c_seg.as_ptr(), dir_flags) };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(false);
            }
            if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(CleanError::OutsideWorkdir(
                    display_path.display().to_string(),
                ));
            }
            return Err(CleanError::ResolvePath {
                path: display_path.display().to_string(),
                detail: err.to_string(),
            });
        }
        // SAFETY: `next_raw >= 0` is a fresh directory descriptor owned exclusively here.
        current = DirHandle::Owned(unsafe { OwnedFd::from_raw_fd(next_raw) });
    }

    let c_leaf = CString::new(leaf.as_bytes())
        .map_err(|_| CleanError::OutsideWorkdir(display_path.display().to_string()))?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `current` is a valid pinned directory descriptor and `c_leaf` is NUL-terminated.
    let stat_rc = unsafe {
        libc::fstatat(
            current.as_raw_fd(),
            c_leaf.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if stat_rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(CleanError::ResolvePath {
            path: display_path.display().to_string(),
            detail: err.to_string(),
        });
    }
    // SAFETY: `fstatat` succeeded and initialized `st`.
    let st = unsafe { st.assume_init() };
    let file_type = st.st_mode & libc::S_IFMT;

    if file_type == libc::S_IFDIR {
        if !allow_directories {
            return Err(CleanError::RemoveFile {
                path: display_path.display().to_string(),
                detail: "refusing to remove directory without -d".to_string(),
            });
        }
        remove_dir_all_pinned_unix(current.as_raw_fd(), &c_leaf, &display_path)
    } else {
        // Regular files, symlinks (including dangling symlinks), and other non-dir entries.
        // SAFETY: `current` is a valid pinned directory descriptor and `c_leaf` is NUL-terminated.
        if unsafe { libc::unlinkat(current.as_raw_fd(), c_leaf.as_ptr(), 0) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(false);
            }
            return Err(CleanError::RemoveFile {
                path: display_path.display().to_string(),
                detail: err.to_string(),
            });
        }
        Ok(true)
    }
}

#[cfg(unix)]
fn remove_dir_all_pinned_unix(
    parent_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    display_path: &Path,
) -> Result<bool, CleanError> {
    use std::{
        ffi::{CStr, CString},
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
    };

    struct DirStreamGuard(*mut libc::DIR);
    impl Drop for DirStreamGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `fdopendir`.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }
    }

    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `parent_fd` is a valid pinned directory descriptor and `name` is NUL-terminated.
    let raw_dir = unsafe { libc::openat(parent_fd, name.as_ptr(), dir_flags) };
    if raw_dir < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(CleanError::OutsideWorkdir(
                display_path.display().to_string(),
            ));
        }
        return Err(CleanError::RemoveFile {
            path: display_path.display().to_string(),
            detail: err.to_string(),
        });
    }
    // SAFETY: `raw_dir >= 0` is a fresh directory descriptor owned exclusively here.
    let dir_fd = unsafe { OwnedFd::from_raw_fd(raw_dir) };

    // Duplicate `dir_fd` for `fdopendir` so `dir_fd` remains usable for `fstatat`/`unlinkat`.
    // SAFETY: `dir_fd` is a valid open directory descriptor.
    let dup_raw = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(CleanError::RemoveFile {
            path: display_path.display().to_string(),
            detail: io::Error::last_os_error().to_string(),
        });
    }
    // SAFETY: `dup_raw` is a valid duplicated directory descriptor; `fdopendir` takes ownership on success.
    let dirp = unsafe { libc::fdopendir(dup_raw) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so we still own `dup_raw`.
        unsafe {
            libc::close(dup_raw);
        }
        return Err(CleanError::RemoveFile {
            path: display_path.display().to_string(),
            detail: err.to_string(),
        });
    }
    let dir_guard = DirStreamGuard(dirp);

    let mut children: Vec<CString> = Vec::new();
    loop {
        errno::set_errno(errno::Errno(0));
        // SAFETY: `dir_guard.0` is a valid live `DIR*`.
        let entry = unsafe { libc::readdir(dir_guard.0) };
        if entry.is_null() {
            let err_num = errno::errno().0;
            if err_num != 0 {
                return Err(CleanError::RemoveFile {
                    path: display_path.display().to_string(),
                    detail: io::Error::from_raw_os_error(err_num).to_string(),
                });
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = c_name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        children.push(c_name.to_owned());
    }
    // Close the `DIR*` stream before recursing so descriptor usage stays O(depth).
    drop(dir_guard);

    for child in children {
        let child_display = display_path.join(OsStr::from_bytes(child.as_bytes()));
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `dir_fd` is valid and `child` is NUL-terminated.
        let stat_rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                child.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if stat_rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                continue;
            }
            return Err(CleanError::RemoveFile {
                path: child_display.display().to_string(),
                detail: err.to_string(),
            });
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        let st = unsafe { st.assume_init() };
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            remove_dir_all_pinned_unix(dir_fd.as_raw_fd(), &child, &child_display)?;
        } else {
            // Unlink files and symlinks (including dangling or dir-pointing symlinks)
            // directly without following them.
            // SAFETY: `dir_fd` is valid and `child` is NUL-terminated.
            if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), child.as_ptr(), 0) } != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(CleanError::RemoveFile {
                        path: child_display.display().to_string(),
                        detail: err.to_string(),
                    });
                }
            }
        }
    }

    drop(dir_fd);

    // SAFETY: `parent_fd` is valid and `name` is NUL-terminated.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(CleanError::RemoveFile {
            path: display_path.display().to_string(),
            detail: err.to_string(),
        });
    }
    Ok(true)
}

#[cfg(not(unix))]
fn remove_clean_candidate_non_unix(
    workdir: &Path,
    relative: &Path,
    parents: &[&OsStr],
    leaf: &OsStr,
    allow_directories: bool,
) -> Result<bool, CleanError> {
    let display_path = workdir.join(relative);
    let mut cur = workdir.to_path_buf();
    for seg in parents {
        cur.push(seg);
        let meta = match fs::symlink_metadata(&cur) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(CleanError::ResolvePath {
                    path: display_path.display().to_string(),
                    detail: err.to_string(),
                });
            }
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(CleanError::OutsideWorkdir(
                display_path.display().to_string(),
            ));
        }
    }

    let leaf_path = cur.join(leaf);
    let leaf_meta = match fs::symlink_metadata(&leaf_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(CleanError::ResolvePath {
                path: display_path.display().to_string(),
                detail: err.to_string(),
            });
        }
    };

    if leaf_meta.file_type().is_symlink() {
        remove_symlink_non_unix(&leaf_path, &display_path)?;
        return Ok(true);
    }
    if leaf_meta.is_dir() {
        if !allow_directories {
            return Err(CleanError::RemoveFile {
                path: display_path.display().to_string(),
                detail: "refusing to remove directory without -d".to_string(),
            });
        }
        remove_dir_all_nofollow_non_unix(&leaf_path)?;
        return Ok(true);
    }

    match crate::utils::atomic_write::remove_file_allow_readonly(&leaf_path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CleanError::RemoveFile {
            path: display_path.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

#[cfg(not(unix))]
fn remove_symlink_non_unix(path: &Path, display_path: &Path) -> Result<(), CleanError> {
    match crate::utils::atomic_write::remove_file_allow_readonly(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(file_err) => match fs::remove_dir(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CleanError::RemoveFile {
                path: display_path.display().to_string(),
                detail: file_err.to_string(),
            }),
        },
    }
}

#[cfg(not(unix))]
fn remove_dir_all_nofollow_non_unix(dir: &Path) -> Result<(), CleanError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(CleanError::RemoveFile {
                path: dir.display().to_string(),
                detail: err.to_string(),
            });
        }
    };
    for entry in entries {
        let entry = entry.map_err(|err| CleanError::RemoveFile {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        let child_path = entry.path();
        let meta = match fs::symlink_metadata(&child_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(CleanError::RemoveFile {
                    path: child_path.display().to_string(),
                    detail: err.to_string(),
                });
            }
        };
        if meta.file_type().is_symlink() {
            remove_symlink_non_unix(&child_path, &child_path)?;
        } else if meta.is_dir() {
            remove_dir_all_nofollow_non_unix(&child_path)?;
        } else {
            match crate::utils::atomic_write::remove_file_allow_readonly(&child_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(CleanError::RemoveFile {
                        path: child_path.display().to_string(),
                        detail: err.to_string(),
                    });
                }
            }
        }
    }
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CleanError::RemoveFile {
            path: dir.display().to_string(),
            detail: err.to_string(),
        }),
    }
}

struct CleanScanResult {
    untracked_files: Vec<PathBuf>,
    untracked_dirs: Vec<PathBuf>,
    directories_visited: u64,
    paths_visited: u64,
}

/// Case-folded lookup of every tracked file, gitlink, and parent directory.
///
/// Worktree spellings are native (`\\`-separated on Windows) while index keys
/// remain `/`-separated. This lookup is only consulted when the effective
/// `core.ignorecase` policy is enabled, and every candidate is still confirmed
/// with `path_case::is_same_file_case_alias` so unrelated files are not kept.
#[derive(Default)]
struct TrackedCaseLookup {
    files_by_fold: HashMap<String, Vec<PathBuf>>,
    directories_by_fold: HashMap<String, Vec<PathBuf>>,
    gitlinks_by_fold: HashMap<String, Vec<PathBuf>>,
}

impl TrackedCaseLookup {
    fn from_index(index: &Index) -> Self {
        let mut lookup = Self::default();
        for stage in 0..=3 {
            for entry in index.tracked_entries(stage) {
                let native = index_path::native_path(Path::new(&entry.name));
                if entry.mode & 0o170000 == 0o160000 {
                    push_folded_path(&mut lookup.gitlinks_by_fold, &native);
                } else {
                    push_folded_path(&mut lookup.files_by_fold, &native);
                }
                let mut parent = native.parent();
                while let Some(directory) = parent {
                    if directory.as_os_str().is_empty() {
                        break;
                    }
                    push_folded_path(&mut lookup.directories_by_fold, directory);
                    parent = directory.parent();
                }
            }
        }
        lookup
    }

    fn matches_file_alias(&self, workdir: &Path, candidate: &Path) -> bool {
        matches_folded_alias(&self.files_by_fold, workdir, candidate)
    }

    fn matches_directory_alias(&self, workdir: &Path, candidate: &Path) -> bool {
        matches_folded_alias(&self.directories_by_fold, workdir, candidate)
    }

    fn matches_gitlink_alias(&self, workdir: &Path, candidate: &Path) -> bool {
        matches_folded_alias(&self.gitlinks_by_fold, workdir, candidate)
    }
}

fn push_folded_path(map: &mut HashMap<String, Vec<PathBuf>>, path: &Path) {
    let key = path_case::fold_path_key(path.to_string_lossy().as_ref());
    let paths = map.entry(key).or_default();
    if !paths.iter().any(|existing| existing == path) {
        paths.push(path.to_path_buf());
    }
}

fn matches_folded_alias(
    map: &HashMap<String, Vec<PathBuf>>,
    workdir: &Path,
    candidate: &Path,
) -> bool {
    let key = path_case::fold_path_key(candidate.to_string_lossy().as_ref());
    map.get(&key).is_some_and(|tracked_paths| {
        tracked_paths
            .iter()
            .any(|tracked| path_case::is_same_file_case_alias(workdir, candidate, tracked))
    })
}

fn is_layer_owned(relative: &Path, layers: &crate::internal::layer::ExclusionSnapshot) -> bool {
    !layers.is_empty()
        && crate::internal::layer::normalize_key(relative).is_some_and(|key| layers.is_owned(&key))
}

/// Evaluate Git's ignore decision for a single entry without walking ancestors:
/// command-line `-e` (`EXC_CMDL`) rules have highest precedence (including `!`
/// negation), overriding standard ignore sources (`.gitignore`, `.libraignore`,
/// `.libra/info/exclude`, `core.excludesFile`). Under `IncludeIgnored` (`-x`),
/// standard ignore sources are disabled and only `-e` applies.
fn is_entry_ignored_at_level(
    workdir: &Path,
    abs_path: &Path,
    is_dir: bool,
    index: &Index,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    if let Some(matcher) = exclude_matcher {
        let candidate = util::normalize_path_for_comparison(abs_path);
        match matcher.matched(&candidate, is_dir) {
            ignore::Match::Ignore(_) => return true,
            ignore::Match::Whitelist(_) => return false,
            ignore::Match::None => {}
        }
    }
    match policy {
        IgnorePolicy::IncludeIgnored => false,
        IgnorePolicy::Respect | IgnorePolicy::OnlyIgnored => {
            util::check_gitignore_with_index_and_layers_as_dir(
                workdir, abs_path, index, layers, is_dir,
            )
        }
    }
}

/// Evaluate whether `relative` is effectively ignored under `policy` and `-e`
/// (`EXC_CMDL`), honoring Git's top-down parent-directory dominance: once an
/// ancestor directory is ignored, every path beneath it is ignored.
fn is_effectively_ignored(
    workdir: &Path,
    relative: &Path,
    is_dir: bool,
    index: &Index,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
) -> bool {
    let comps: Vec<_> = relative.components().collect();
    let mut cur = workdir.to_path_buf();
    for comp in comps.iter().take(comps.len().saturating_sub(1)) {
        cur.push(comp.as_os_str());
        if is_entry_ignored_at_level(workdir, &cur, true, index, policy, exclude_matcher, layers) {
            return true;
        }
    }
    if let Some(last) = comps.last() {
        cur.push(last.as_os_str());
    }
    is_entry_ignored_at_level(
        workdir,
        &cur,
        is_dir,
        index,
        policy,
        exclude_matcher,
        layers,
    )
}

/// Single-pass pruning directory walk for `libra clean` (`GAW-06`).
///
/// Prunes directories excluded by `-e` (`EXC_CMDL`) or standard ignore rules
/// under `IgnorePolicy::Respect` / `IgnorePolicy::IncludeIgnored` BEFORE calling
/// `fs::read_dir`, integrates nested-repository protection (skipping it
/// completely when `remove_nested_repos` is true, i.e. `-f -f`), preserves
/// `GAW-07`'s `-X -e` semantics and `libra layer` overlay protection, and
/// counts `directories_visited` / `paths_visited` for `GIT_TRACE2_PERF`.
fn scan_clean_candidates(
    workdir: &Path,
    scan_root: &Path,
    index: &Index,
    policy: IgnorePolicy,
    exclude_matcher: Option<&ignore::gitignore::Gitignore>,
    layers: &crate::internal::layer::ExclusionSnapshot,
    remove_nested_repos: bool,
) -> Result<CleanScanResult, CleanError> {
    let ignore_case = path_case::effective_ignore_case_for_dir_sync(workdir)
        .map_err(|error| CleanError::Config(error.to_string()))?;
    let tracked_case = if ignore_case {
        TrackedCaseLookup::from_index(index)
    } else {
        TrackedCaseLookup::default()
    };
    let mut result = CleanScanResult {
        untracked_files: Vec::new(),
        untracked_dirs: Vec::new(),
        directories_visited: 0,
        paths_visited: 0,
    };

    let initial_ignored = match scan_root.strip_prefix(workdir) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            is_effectively_ignored(workdir, rel, true, index, policy, exclude_matcher, layers)
        }
        _ => false,
    };
    if initial_ignored && matches!(policy, IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored) {
        result.directories_visited = 1;
        return Ok(result);
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_dir(
        dir: &Path,
        scan_root: &Path,
        workdir: &Path,
        dir_ignored: bool,
        index: &Index,
        ignore_case: bool,
        tracked_case: &TrackedCaseLookup,
        policy: IgnorePolicy,
        exclude_matcher: Option<&ignore::gitignore::Gitignore>,
        layers: &crate::internal::layer::ExclusionSnapshot,
        remove_nested_repos: bool,
        result: &mut CleanScanResult,
        // Returns `(can_remove_whole, has_removable)`:
        // - `can_remove_whole`: true iff the entire subtree may be removed as a
        //   single directory (nothing inside must survive AND the directory
        //   itself is eligible under `policy`).
        // - `has_removable`: true iff at least one removable item exists inside.
    ) -> Result<(bool, bool), CleanError> {
        result.directories_visited += 1;
        let entries = fs::read_dir(dir).map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
        let mut has_protected = false;
        let mut has_removable = false;
        let mut subdirs: Vec<(PathBuf, bool)> = Vec::new();

        for entry in entries {
            let entry = entry.map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
            result.paths_visited += 1;
            let name = entry.file_name();
            if name == OsStr::new(util::GIT_DIR) || name == OsStr::new(util::ROOT_DIR) {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(workdir)
                .map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
            let is_dir = entry
                .file_type()
                .map_err(|e| CleanError::ScanUntracked(e.to_string()))?
                .is_dir();

            if is_dir {
                // Tracked gitlink directories are always protected. A gitlink
                // whose on-disk directory casing differs from the index is
                // protected through the same alias check as tracked files.
                let exact_gitlink =
                    index_path::key_from_path(relative).is_some_and(|relative_key| {
                        worktree::index_has_any_stage(index, &relative_key)
                    });
                let gitlink_alias =
                    ignore_case && tracked_case.matches_gitlink_alias(workdir, relative);
                if exact_gitlink || gitlink_alias {
                    has_protected = true;
                    continue;
                }
                // Under Respect or IncludeIgnored, prune ignored/excluded
                // directories BEFORE calling `fs::read_dir` (and before probing
                // for nested `.git`/`.libra`) so `-e <dir>` never descends into
                // excluded subtrees (`GAW-06` / `TC-0558`). Under OnlyIgnored,
                // we still descend into ignored directories because they may
                // hold tracked files (e.g. `src/part1.c` under `-d -X -e src`)
                // or layer overlays.
                let subdir_ignored = dir_ignored
                    || is_entry_ignored_at_level(
                        workdir,
                        &path,
                        true,
                        index,
                        policy,
                        exclude_matcher,
                        layers,
                    );
                if subdir_ignored
                    && matches!(policy, IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored)
                {
                    has_protected = true;
                    continue;
                }

                // WC-04 / REMOVE_DIR_KEEP_NESTED_GIT: a nested repository (a
                // subdirectory containing `.git` or `.libra`) is protected
                // under a single force. Under `-f -f` (`remove_nested_repos`),
                // skip nested-repo checks completely.
                if !remove_nested_repos
                    && (path.join(util::GIT_DIR).exists() || path.join(util::ROOT_DIR).exists())
                {
                    has_protected = true;
                    continue;
                }

                subdirs.push((path, subdir_ignored));
            } else {
                // Materialized layer overlays must always survive.
                if is_layer_owned(relative, layers) {
                    has_protected = true;
                    continue;
                }
                let relative_key = index_path::key_from_path(relative).ok_or_else(|| {
                    CleanError::ScanUntracked(format!("path {:?} is not valid UTF-8", relative))
                })?;
                let tracked_file_alias = ignore_case
                    && (tracked_case.matches_file_alias(workdir, relative)
                        || tracked_case.matches_gitlink_alias(workdir, relative));
                if worktree::index_has_any_stage(index, &relative_key) || tracked_file_alias {
                    has_protected = true;
                    continue;
                }
                let file_ignored = dir_ignored
                    || is_entry_ignored_at_level(
                        workdir,
                        &path,
                        false,
                        index,
                        policy,
                        exclude_matcher,
                        layers,
                    );
                let selected = match policy {
                    IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored => !file_ignored,
                    IgnorePolicy::OnlyIgnored => file_ignored,
                };
                if selected {
                    result.untracked_files.push(relative.to_path_buf());
                    has_removable = true;
                } else {
                    has_protected = true;
                }
            }
        }

        // RECURSE FIRST, then decide about this directory. `clean -d` removes a
        // directory TREE, so content that must survive anywhere beneath it
        // protects the whole path — deciding before the recursion queued
        // `dst` for removal while `dst/nested/overlay.txt` was still
        // undiscovered, and the tree took the protected file with it.
        for (subdir, subdir_ignored) in subdirs {
            let (child_removable_whole, child_has_removable) = scan_dir(
                &subdir,
                scan_root,
                workdir,
                subdir_ignored,
                index,
                ignore_case,
                tracked_case,
                policy,
                exclude_matcher,
                layers,
                remove_nested_repos,
                result,
            )?;
            if !child_removable_whole {
                has_protected = true;
            }
            if child_has_removable {
                has_removable = true;
            }
        }

        if dir == scan_root {
            return Ok((false, has_removable));
        }
        let relative = dir
            .strip_prefix(workdir)
            .map_err(|e| CleanError::ScanUntracked(e.to_string()))?;
        if relative.as_os_str().is_empty() {
            return Ok((false, has_removable));
        }
        // Preserve a tracked parent directory whose on-disk casing differs
        // from the index, while still having descended to clean its untracked
        // children above.
        if ignore_case && tracked_case.matches_directory_alias(workdir, relative) {
            has_protected = true;
        }

        if !has_protected {
            let should_include = match policy {
                IgnorePolicy::Respect | IgnorePolicy::IncludeIgnored => !dir_ignored,
                IgnorePolicy::OnlyIgnored => dir_ignored || has_removable,
            };
            if should_include {
                result.untracked_dirs.push(relative.to_path_buf());
                return Ok((true, true));
            }
        }

        Ok((false, has_removable))
    }

    scan_dir(
        scan_root,
        scan_root,
        workdir,
        initial_ignored,
        index,
        ignore_case,
        &tracked_case,
        policy,
        exclude_matcher,
        layers,
        remove_nested_repos,
        &mut result,
    )?;
    Ok(result)
}

fn clean_cli_error(error: CleanError) -> CliError {
    match error {
        CleanError::MissingMode => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("use 'libra clean -n' to preview removals.")
            .with_hint("use 'libra clean -f' to remove untracked files."),
        CleanError::InvalidArgs(message) => {
            CliError::fatal(format!("invalid arguments: {message}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        }
        CleanError::Config(message) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128),
        CleanError::LoadIndex(message) => {
            CliError::fatal(format!("failed to load index: {message}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ScanUntracked(message) => {
            CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ResolveWorkdir(message) => {
            CliError::fatal(format!("failed to resolve working directory: {message}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::ResolvePath { path, detail } => {
            CliError::fatal(format!("failed to resolve path {path}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CleanError::OutsideWorkdir(path) => {
            CliError::fatal(format!("refusing to remove path outside workdir: {path}"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        }
        CleanError::RemoveFile { path, detail } => {
            CliError::fatal(format!("failed to remove {path}: {detail}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{CleanError, clean_cli_error, format_clean_display_path};
    use crate::utils::error::StableErrorCode;

    #[test]
    fn format_clean_display_path_normalizes_separators() {
        #[cfg(windows)]
        let (workdir, cwd) = (Path::new(r"C:\repo"), Path::new(r"C:\repo\src"));
        #[cfg(not(windows))]
        let (workdir, cwd) = (Path::new("/repo"), Path::new("/repo/src"));

        assert_eq!(
            format_clean_display_path(workdir, workdir, "docs/tmp.log"),
            "docs/tmp.log"
        );
        assert_eq!(
            format_clean_display_path(workdir, cwd, "root.log"),
            "../root.log"
        );
    }

    #[cfg(windows)]
    #[test]
    fn format_clean_display_path_handles_windows_prefix_and_drive_case() {
        assert_eq!(
            format_clean_display_path(
                Path::new(r"\\?\C:\Repo"),
                Path::new(r"c:\Repo\src"),
                "root.log",
            ),
            "../root.log"
        );
        assert_eq!(
            format_clean_display_path(
                Path::new("relative-workdir"),
                Path::new(r"C:\Repo"),
                r"docs\tmp.log",
            ),
            "docs/tmp.log"
        );
    }

    #[test]
    fn resolve_workdir_cli_error_keeps_context() {
        let error = clean_cli_error(CleanError::ResolveWorkdir("permission denied".to_string()));

        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            error
                .message()
                .contains("failed to resolve working directory"),
            "unexpected error message: {}",
            error.message()
        );
    }

    /// Pin the `Display` format for every variant of [`CleanError`].
    /// These strings are used as the CliError message via
    /// `clean_cli_error` and surface in both human and `--json`
    /// envelopes for the `clean` subcommand.
    #[test]
    fn clean_error_display_pins_each_variant() {
        assert_eq!(
            CleanError::MissingMode.to_string(),
            "clean requires -f or -n (use -f to remove files, -n to dry-run)",
        );
        assert_eq!(
            CleanError::InvalidArgs("--fff is not a valid flag".to_string()).to_string(),
            "invalid arguments: --fff is not a valid flag",
        );
        assert_eq!(
            CleanError::LoadIndex("index file corrupt".to_string()).to_string(),
            "failed to load index: index file corrupt",
        );
        // ScanUntracked echoes the inner string verbatim.
        assert_eq!(
            CleanError::ScanUntracked("walk failed at /tmp".to_string()).to_string(),
            "walk failed at /tmp",
        );
        assert_eq!(
            CleanError::ResolveWorkdir("permission denied".to_string()).to_string(),
            "failed to resolve working directory: permission denied",
        );
        assert_eq!(
            CleanError::ResolvePath {
                path: "src/foo.rs".to_string(),
                detail: "no such file".to_string(),
            }
            .to_string(),
            "failed to resolve path src/foo.rs: no such file",
        );
        assert_eq!(
            CleanError::OutsideWorkdir("/tmp/elsewhere".to_string()).to_string(),
            "refusing to remove path outside workdir: /tmp/elsewhere",
        );
        assert_eq!(
            CleanError::RemoveFile {
                path: "build/artifact.o".to_string(),
                detail: "permission denied".to_string(),
            }
            .to_string(),
            "failed to remove build/artifact.o: permission denied",
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_clean_removes_dangling_symlink_and_rejects_symlink_parent_or_escape() {
        use std::{fs, os::unix::fs::symlink, path::Path};

        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = tmp.path().join("work");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&workdir).expect("create workdir");
        fs::create_dir_all(&outside).expect("create outside");
        let victim = outside.join("victim.txt");
        fs::write(&victim, "do not delete\n").expect("write victim");

        // 1. Dangling symlink is removed cleanly.
        let dangling = workdir.join("dangling-link");
        symlink("/nonexistent/libra-clean-dangling-target", &dangling)
            .expect("create dangling symlink");
        assert!(
            super::remove_clean_candidate_pinned(&workdir, Path::new("dangling-link"), false)
                .expect("remove dangling symlink")
        );
        assert!(
            fs::symlink_metadata(&dangling).is_err(),
            "dangling symlink must be unlinked"
        );

        // 2. Candidate whose parent directory is a symlink fails closed without touching victim.
        symlink(&outside, workdir.join("parent-link")).expect("create parent symlink");
        let err = super::remove_clean_candidate_pinned(
            &workdir,
            Path::new("parent-link/victim.txt"),
            false,
        )
        .expect_err("symlink parent must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::ConflictOperationBlocked);
        assert!(victim.exists(), "external victim must survive");

        // 3. Crafted parent-dir escape path fails closed without touching victim.
        let err_escape = super::remove_clean_candidate_pinned(
            &workdir,
            Path::new("../outside/victim.txt"),
            false,
        )
        .expect_err("escape path must fail closed");
        assert_eq!(
            err_escape.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            victim.exists(),
            "external victim must survive escape attempt"
        );

        // 4. Directory removal under `-d` unlinks nested symlinks without descending into target.
        let nested_dir = workdir.join("nested-dir");
        fs::create_dir_all(&nested_dir).expect("create nested-dir");
        symlink(&outside, nested_dir.join("dir-link")).expect("create nested dir symlink");
        symlink("/nonexistent/nested-dangling", nested_dir.join("dangling"))
            .expect("create nested dangling symlink");
        assert!(
            super::remove_clean_candidate_pinned(&workdir, Path::new("nested-dir"), true)
                .expect("remove nested-dir")
        );
        assert!(!nested_dir.exists());
        assert!(
            victim.exists(),
            "directory symlink target outside workdir must remain untouched"
        );
    }
}
