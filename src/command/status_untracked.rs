use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use git_internal::internal::index::Index;
use libra_core::internal::status_types::WorkdirPathProjector;

use super::{
    status::{Changes, StatusError, StatusIndexSnapshot, UntrackedFiles},
    status_untracked_paths::{
        TrackedPaths, collapse_untracked_directories, directory_marker, is_top_level_path,
        sort_paths,
    },
};
use crate::utils::util;

pub(crate) struct StatusWorktreeChanges {
    pub(crate) unstaged: Changes,
    /// Index v3 intent-to-add entries whose working-tree file still exists.
    /// Git reports these as an UNSTAGED new file (` A`), not as a staged
    /// addition plus a worktree modification: the empty blob in the index is a
    /// placeholder, not content (WT-06, ADR-WT-05). A path whose worktree file
    /// is gone stays in `unstaged.deleted`, matching Git's ` D` row.
    pub(crate) intent_to_add: Vec<PathBuf>,
    pub(crate) ignored_files: Vec<PathBuf>,
    /// ADR-FM-06 (#470 FM-05): tracked regular files whose index mode is
    /// executable (100755), whose working-tree owner execute bit is missing,
    /// and whose content matches the index — the legacy-materialization shape
    /// that only a human `status` long output repairs with a hint.
    pub(crate) mode_fix_candidates: Vec<PathBuf>,
    /// §B.3.3 accumulator protocol: paths the scan could not inspect
    /// (workdir-relative). Text formats fail closed on any entry; JSON
    /// reports the partial result plus `data.io_blocked[]`.
    pub(crate) io_blocked: Vec<crate::command::status_probe::IoBlockedEvent>,
}

struct WorkdirScan {
    untracked: Vec<PathBuf>,
    ignored: Vec<PathBuf>,
    io_blocked: Vec<crate::command::status_probe::IoBlockedEvent>,
}

#[derive(Clone, Copy)]
struct ScanEntry<'a> {
    absolute: &'a Path,
    relative: &'a Path,
}

/// A path whose inspection exceeded the per-operation deadline (§B.3.3).
/// Distinct from a plain I/O error so consumers can tell "the mount is
/// hung" apart from "the read failed".
fn io_timeout_event(path: &Path) -> crate::command::status_probe::IoBlockedEvent {
    crate::command::status_probe::IoBlockedEvent {
        path: path.to_path_buf(),
        reason: crate::command::status_probe::IoBlockedReason::IoTimeout,
        absorbed: false,
    }
}

fn io_blocked_event(
    path: &Path,
    error: &io::Error,
) -> crate::command::status_probe::IoBlockedEvent {
    use crate::command::status_probe::{IoBlockedEvent, IoBlockedReason};
    IoBlockedEvent {
        path: path.to_path_buf(),
        // `TimedOut` is its own reason in the public taxonomy: a reclaimed
        // deadline means "the mount is hung", which callers act on
        // differently from an ordinary read failure. Folding it into
        // `IoError` would silently break the documented enum.
        reason: match error.kind() {
            io::ErrorKind::PermissionDenied => IoBlockedReason::PermissionDenied,
            io::ErrorKind::TimedOut => IoBlockedReason::IoTimeout,
            _ => IoBlockedReason::IoError,
        },
        absorbed: false,
    }
}

#[cfg(all(test, unix))]
pub(crate) fn collect_status_worktree_changes(
    untracked_mode: UntrackedFiles,
    include_ignored: bool,
    ignore_case: bool,
    file_mode: bool,
) -> Result<StatusWorktreeChanges, StatusError> {
    let snapshot = super::status::load_status_index_snapshot()?;
    collect_status_worktree_changes_with_snapshot(
        &snapshot,
        untracked_mode,
        include_ignored,
        ignore_case,
        file_mode,
    )
}

/// Shared path-retention budget for bounded status collection (`MC-33`).
///
/// Shared path-retention and directory-traversal budget for bounded status
/// collection (`MC-33`).
///
/// Unbounded mode (`max_paths = None`) preserves exact CLI behavior and passes
/// `usize::MAX` to directory reads. Bounded mode stops discovering new paths
/// once either `retained` or `visited` reaches `max_paths` and records
/// `exhausted = true` so the caller marks `base_scan_complete = false`,
/// `complete = false`, and `is_clean = false`.
#[derive(Debug, Clone)]
pub(crate) struct ScanPathBudget {
    max_paths: Option<usize>,
    retained: usize,
    visited: usize,
    exhausted: bool,
}

impl ScanPathBudget {
    pub(crate) fn unbounded() -> Self {
        Self {
            max_paths: None,
            retained: 0,
            visited: 0,
            exhausted: false,
        }
    }

    pub(crate) fn bounded(max_paths: usize) -> Self {
        Self {
            max_paths: Some(max_paths),
            retained: 0,
            visited: 0,
            exhausted: false,
        }
    }

    pub(crate) fn is_bounded(&self) -> bool {
        self.max_paths.is_some()
    }

    /// Remaining traversal/queue capacity (bounded by the stricter of `visited`
    /// and `retained` so clean/ignored/empty trees cannot bypass `max_paths`).
    pub(crate) fn remaining_traversal(&self) -> usize {
        self.max_paths.map_or(usize::MAX, |max| {
            max.saturating_sub(self.visited.max(self.retained))
        })
    }

    #[cfg(debug_assertions)]
    pub(crate) fn retained(&self) -> usize {
        self.retained
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    pub(crate) fn mark_exhausted(&mut self) {
        if self.max_paths.is_some() {
            self.exhausted = true;
        }
    }

    pub(crate) fn try_take(&mut self) -> bool {
        match self.max_paths {
            Some(max) if self.retained >= max => {
                self.exhausted = true;
                false
            }
            _ => {
                self.retained += 1;
                true
            }
        }
    }

    /// Charge one discovered filesystem entry against the traversal budget.
    pub(crate) fn try_visit(&mut self) -> bool {
        match self.max_paths {
            Some(max) if self.visited >= max => {
                self.exhausted = true;
                false
            }
            _ => {
                self.visited += 1;
                true
            }
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) fn collect_status_worktree_changes_with_snapshot(
    snapshot: &StatusIndexSnapshot,
    untracked_mode: UntrackedFiles,
    include_ignored: bool,
    ignore_case: bool,
    file_mode: bool,
) -> Result<StatusWorktreeChanges, StatusError> {
    let mut budget = ScanPathBudget::unbounded();
    collect_status_worktree_changes_with_snapshot_bounded(
        snapshot,
        untracked_mode,
        include_ignored,
        ignore_case,
        file_mode,
        crate::internal::config::default_core_symlinks(),
        &mut budget,
    )
}

pub(crate) fn collect_status_worktree_changes_with_snapshot_bounded(
    snapshot: &StatusIndexSnapshot,
    untracked_mode: UntrackedFiles,
    include_ignored: bool,
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
    budget: &mut ScanPathBudget,
) -> Result<StatusWorktreeChanges, StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let index = &snapshot.index;
    let tracked = TrackedPaths::from_index(index, ignore_case);
    let mut io_blocked: Vec<crate::command::status_probe::IoBlockedEvent> = Vec::new();
    let mut mode_fix_candidates: Vec<PathBuf> = Vec::new();
    // SP-04: use the mtime captured from the exact open file handle of this
    // index snapshot rather than re-statting the index path after load.
    let index_file_mtime = snapshot.mtime;
    let (mut unstaged, intent_to_add) = collect_tracked_worktree_changes(
        &workdir,
        index,
        tracked.files(),
        &mut io_blocked,
        index_file_mtime,
        file_mode,
        symlinks_enabled,
        &mut mode_fix_candidates,
        budget,
    )?;
    let mut ignored_files = Vec::new();

    if !matches!(untracked_mode, UntrackedFiles::No) && !budget.is_exhausted() {
        let mut scan = scan_workdir(
            &workdir,
            index,
            &tracked,
            untracked_mode,
            include_ignored,
            budget,
        )?;
        io_blocked.append(&mut scan.io_blocked);
        unstaged.new = if matches!(untracked_mode, UntrackedFiles::Normal) {
            collapse_untracked_directories(scan.untracked, &tracked)
        } else {
            sort_paths(scan.untracked)
        };
        ignored_files = if matches!(untracked_mode, UntrackedFiles::Normal) {
            collapse_untracked_directories(scan.ignored, &tracked)
        } else {
            sort_paths(scan.ignored)
        };
    } else if !matches!(untracked_mode, UntrackedFiles::No) && budget.is_exhausted() {
        budget.mark_exhausted();
    }

    io_blocked.sort_by_key(|event| crate::command::status::raw_path_sort_key(&event.path));
    io_blocked.dedup_by(|a, b| a.path == b.path);
    Ok(StatusWorktreeChanges {
        unstaged,
        intent_to_add,
        ignored_files,
        mode_fix_candidates,
        io_blocked,
    })
}

pub(crate) fn changes_to_current_directory_with(
    mut changes: Changes,
    projector: &WorkdirPathProjector,
) -> Changes {
    changes.new = changes
        .new
        .into_iter()
        .map(|path| path_to_current_preserving_directory_marker_with(path, projector))
        .collect();
    changes.modified = changes
        .modified
        .into_iter()
        .map(|path| projector.to_current(path))
        .collect();
    changes.deleted = changes
        .deleted
        .into_iter()
        .map(|path| projector.to_current(path))
        .collect();
    changes.renamed = changes
        .renamed
        .into_iter()
        .map(|(old, new)| (projector.to_current(old), projector.to_current(new)))
        .collect();
    changes
}

fn path_to_current_preserving_directory_marker_with(
    path: PathBuf,
    projector: &WorkdirPathProjector,
) -> PathBuf {
    if !path.to_string_lossy().ends_with('/') {
        return projector.to_current(path);
    }

    let relative = projector.to_current(&path);
    directory_marker(&relative)
}

/// Adapt a worker `CapturedStat` into the SystemTime triple the shared
/// [`crate::utils::stat_diff`] helper compares.
fn captured_stat_times(
    metadata: &crate::command::status_io_worker::CapturedStat,
) -> (std::time::SystemTime, std::time::SystemTime) {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn at(seconds: i64, nanos: i64) -> SystemTime {
        if seconds < 0 {
            return UNIX_EPOCH;
        }
        let nanos = u32::try_from(nanos)
            .ok()
            .filter(|nanos| *nanos < 1_000_000_000)
            .unwrap_or(0);
        UNIX_EPOCH + Duration::new(seconds as u64, nanos)
    }
    (
        at(metadata.ctime_sec, metadata.ctime_nsec),
        at(metadata.mtime_sec, metadata.mtime_nsec),
    )
}

/// Whether any parent component of a tracked relative path is a symlink.
pub(crate) fn tracked_path_has_symlink_leading_component(workdir: &Path, file: &Path) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    let mut current = workdir.to_path_buf();
    for component in parent.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

/// Whether the index entry's cached stat data disagrees with `metadata`
/// (the `ctime`/`mtime`/`size` triple `Index::is_modified` compares).
pub(crate) fn entry_stat_differs(
    entry: &git_internal::internal::index::IndexEntry,
    metadata: &crate::command::status_io_worker::CapturedStat,
    index_file_mtime: Option<std::time::SystemTime>,
) -> bool {
    let (ctime, mtime) = captured_stat_times(metadata);
    crate::utils::stat_diff::index_entry_stat_differs(
        entry,
        ctime,
        mtime,
        metadata.len(),
        index_file_mtime,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_tracked_worktree_changes(
    workdir: &Path,
    index: &Index,
    tracked_files: &[PathBuf],
    io_blocked: &mut Vec<crate::command::status_probe::IoBlockedEvent>,
    index_file_mtime: Option<std::time::SystemTime>,
    file_mode: bool,
    symlinks_enabled: bool,
    mode_fix_candidates: &mut Vec<PathBuf>,
    budget: &mut ScanPathBudget,
) -> Result<(Changes, Vec<PathBuf>), StatusError> {
    let mut changes = Changes::default();
    let mut intent_to_add: Vec<PathBuf> = Vec::new();
    let conversion = crate::command::status_io_worker::ConversionScan::new(workdir, index)
        .map_err(|source| StatusError::FileHash {
            path: workdir.to_path_buf(),
            source,
        })?;
    let (sources_before, policy_valid) = match conversion.probe(None) {
        Ok((sources, valid)) => (Some(sources), valid),
        // A blocked nested source invalidates stat reuse, not the readable
        // paths. Per-path reads below retain the partial-result contract.
        Err(_) => (None, false),
    };
    let blocked_before = io_blocked.len();
    for file in tracked_files {
        if budget.is_bounded() && (budget.remaining_traversal() == 0 || !budget.try_visit()) {
            budget.mark_exhausted();
            break;
        }
        // §B.6.1: an index key is a UTF-8 string by construction, so this
        // only fires if a path arrives from somewhere else. Skip the KEYED
        // comparisons rather than failing the whole status — the contract is
        // that a non-UTF-8 name costs rename candidacy, never the command.
        let Some(file_key) = crate::utils::index_path::key_from_path(file) else {
            continue;
        };
        // SP-04: look up the stage-0 index entry once and reuse the reference
        // across all checks in this iteration instead of repeating BTreeMap
        // lookups for flags, mode, stat comparison, and hash verification.
        let file_str = file_key.as_str();
        let stage0_entry = index.get(file_str, 0);
        // ADR-SW-04 item 1: a skip-worktree entry is a sparse-checkout path
        // whose worktree copy may legitimately be absent or stale; it is
        // never a status change.
        if stage0_entry.is_some_and(|entry| entry.flags.skip_worktree || entry.flags.assume_valid) {
            continue;
        }
        // Git's `has_symlink_leading_path`: a tracked path (including a nested
        // gitlink) with any symlink among its leading components is treated as
        // deleted in the worktree, never traversed (which could loop or leave
        // the repository).
        if tracked_path_has_symlink_leading_component(workdir, file) {
            if !budget.try_take() {
                break;
            }
            changes.deleted.push(file.clone());
            continue;
        }
        // A gitlink (mode 0o160000) records a submodule COMMIT, not a blob:
        // hashing the directory as file content would fail and be reported
        // as an unreadable path. Submodule status is out of R0 scope, so the
        // entry is skipped rather than mis-reported.
        if stage0_entry.is_some_and(|entry| entry.mode == 0o160000) {
            continue;
        }
        let file_abs = workdir.join(file);
        // A tracked path that is genuinely gone is a deletion; but a real I/O
        // error (permission denied, I/O failure) only means "can't tell" — it
        // must NOT be reported as a deletion NOR fabricated as clean
        // (§B.6.0.1/§B.3.3): record the event, keep everything already
        // collected, and continue with the remaining tracked files. Text
        // formats fail closed at render time; JSON reports the partial
        // result with `data.io_blocked[]`.
        // §B.3.3: both the stat and the content read run under the
        // per-operation deadline. A hung mount (or a FIFO left in the tree)
        // must reclaim the caller and report the path blocked — never wedge
        // `status` forever, and never let the timeout read as "clean".
        let stat = match crate::command::status_io_worker::deadline_stat(&file_abs) {
            Ok(result) => result,
            Err(()) => {
                if !budget.try_take() {
                    break;
                }
                io_blocked.push(io_timeout_event(file));
                continue;
            }
        };
        let metadata = match stat {
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                if !budget.try_take() {
                    break;
                }
                changes.deleted.push(file.clone());
                continue;
            }
            Err(source) => {
                if !budget.try_take() {
                    break;
                }
                io_blocked.push(io_blocked_event(file, &source));
                continue;
            }
            Ok(metadata) => metadata,
        };
        // WT-06: an intent-to-add entry is a placeholder for a NEW file, not
        // staged content. Git's `.A` row means "worktree addition, index
        // untouched", so it must not be compared against the empty blob as a
        // modification. A missing worktree file was already classified as a
        // deletion above (Git's `.D`).
        if stage0_entry.is_some_and(|entry| entry.flags.intent_to_add) {
            if !budget.try_take() {
                break;
            }
            intent_to_add.push(file.clone());
            continue;
        }
        if stage0_entry.is_some_and(|entry| {
            let index_is_link = entry.mode & 0o170000 == 0o120000;
            if index_is_link && !symlinks_enabled {
                // With core.symlinks=false a 120000 entry is expected to be a
                // regular file containing the target bytes. Compare its
                // content below instead of reporting a spurious mode change.
                metadata.is_symlink || metadata.is_dir || !metadata.is_file
            } else {
                index_is_link != metadata.is_symlink || metadata.is_dir
            }
        }) {
            if !budget.try_take() {
                break;
            }
            changes.modified.push(file.clone());
            continue;
        }
        // ADR-FM-05: with core.fileMode=true a regular file whose owner
        // execute bit differs from the index is a mode-only modification.
        if file_mode
            && metadata.is_file
            && !metadata.is_symlink
            && let Some(entry) = stage0_entry
            && entry.mode & 0o100000 == 0o100000
            && (entry.mode & 0o111 != 0) != (metadata.mode & 0o111 != 0)
        {
            if !budget.try_take() {
                break;
            }
            changes.modified.push(file.clone());
            // ADR-FM-06: the executable-bit-lost direction with identical
            // content is the legacy-materialization repair candidate.
            if entry.mode & 0o111 != 0
                && metadata.mode & 0o111 == 0
                && let Ok(hash) = conversion.hash(&file_abs)
                && entry.hash == hash
            {
                mode_fix_candidates.push(file.clone());
            }
            continue;
        }
        // Compare against the metadata we ALREADY hold rather than calling
        // `Index::is_modified`, which re-stats the path and `unwrap()`s the
        // result: a path deleted or made unreadable between the two stats
        // would panic the whole command instead of degrading to an
        // `io_blocked[]` partial. Same fields, one stat, no panic.
        let stat_differs =
            stage0_entry.is_none_or(|entry| entry_stat_differs(entry, &metadata, index_file_mtime));
        if !policy_valid || stat_differs {
            let hashed = conversion.hash(&file_abs);
            match hashed {
                Ok(file_hash) => {
                    if stage0_entry.is_none_or(|entry| entry.hash != file_hash) {
                        if !budget.try_take() {
                            break;
                        }
                        changes.modified.push(file.clone());
                    }
                }
                Err(source) => {
                    if !budget.try_take() {
                        break;
                    }
                    io_blocked.push(io_blocked_event(file, &source));
                    continue;
                }
            }
        }
    }
    // A source edit/removal during the scan must not mint a certificate or
    // return a clean result assembled under two different conversion rules.
    let may_record = !budget.is_exhausted()
        && sources_before.is_some()
        && changes.modified.is_empty()
        && changes.deleted.is_empty()
        && intent_to_add.is_empty()
        && io_blocked.len() == blocked_before;
    match conversion.probe(sources_before.as_deref().filter(|_| may_record)) {
        Ok((sources_after, _)) if sources_before.as_deref() == Some(sources_after.as_str()) => {}
        // Path-local failures already make the result incomplete and forbid
        // a certificate. Do not replace those paths with a root-level error.
        Err(_) if io_blocked.len() > blocked_before => {}
        Ok(_) if sources_before.is_none() && io_blocked.len() > blocked_before => {}
        Ok(_) => {
            if budget.try_take() {
                io_blocked.push(io_blocked_event(
                    Path::new("."),
                    &io::Error::new(
                        io::ErrorKind::Interrupted,
                        "attributes changed during status; retry the command",
                    ),
                ));
            }
        }
        Err(error) => {
            if budget.try_take() {
                io_blocked.push(io_blocked_event(Path::new("."), &error));
            }
        }
    }
    intent_to_add.sort();
    intent_to_add.dedup();
    Ok((changes, intent_to_add))
}

fn scan_workdir(
    workdir: &Path,
    index: &Index,
    tracked: &TrackedPaths,
    untracked_mode: UntrackedFiles,
    include_ignored: bool,
    budget: &mut ScanPathBudget,
) -> Result<WorkdirScan, StatusError> {
    let _ignore_walk = util::begin_secure_ignore_walk();
    let mut scan = WorkdirScan {
        untracked: Vec::new(),
        ignored: Vec::new(),
        io_blocked: Vec::new(),
    };
    let mut pending_dirs = vec![workdir.to_path_buf()];

    while let Some(dir) = pending_dirs.pop() {
        if budget.is_bounded() && budget.remaining_traversal() == 0 {
            budget.mark_exhausted();
            break;
        }
        let dir_rel = dir.strip_prefix(workdir).unwrap_or(&dir).to_path_buf();
        // Revalidate the directory we are about to classify children of.
        // Ignore sources for those children include `dir/.gitignore` via
        // pathname I/O; a post-listing swap must not redirect that read.
        if dir != workdir {
            match crate::command::status_io_worker::deadline_marker_probe(&dir) {
                Err(()) => {
                    // Unreadable revalidation: keep the collapsed `dir/`
                    // marker and record the block (same contract as
                    // DirVisibility::Blocked). Dropping the marker made
                    // status look like the directory was absent.
                    if !budget.try_take() {
                        break;
                    }
                    scan.untracked.push(directory_marker(&dir_rel));
                    let mut event = io_timeout_event(&dir_rel);
                    event.absorbed = true;
                    if budget.try_take() {
                        scan.io_blocked.push(event);
                    }
                    continue;
                }
                Ok(Err(source)) => {
                    if !budget.try_take() {
                        break;
                    }
                    scan.untracked.push(directory_marker(&dir_rel));
                    let mut event = io_blocked_event(&dir_rel, &source);
                    event.absorbed = true;
                    if budget.try_take() {
                        scan.io_blocked.push(event);
                    }
                    continue;
                }
                Ok(Ok(true)) => {
                    // Nested repository acquired after queueing — do not scan.
                    continue;
                }
                Ok(Ok(_)) => {}
            }
        }
        // §B.3.3 / WIO-01: listing runs in the out-of-process worker. A
        // no-progress timeout keeps checkpointed entries and marks the
        // directory `IoBlocked` instead of hanging or discarding partial.
        // MC-33: bounded mode passes the remaining traversal budget instead of
        // `usize::MAX` so directory enumeration itself stays bounded even across
        // clean, ignored, or empty directory trees.
        let dir_limit = budget.remaining_traversal();
        if budget.is_bounded() && dir_limit == 0 {
            budget.mark_exhausted();
            break;
        }
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listing =
            match crate::command::status_io_worker::deadline_read_dir(&dir, dir_limit, &progress) {
                Err(()) => {
                    if dir != workdir {
                        if !budget.try_take() {
                            break;
                        }
                        scan.untracked.push(directory_marker(&dir_rel));
                        let mut event = io_timeout_event(&dir_rel);
                        event.absorbed = true;
                        if budget.try_take() {
                            scan.io_blocked.push(event);
                        }
                    } else if budget.try_take() {
                        scan.io_blocked.push(io_timeout_event(&dir_rel));
                    }
                    continue;
                }
                Ok(Err(source)) if source.kind() == io::ErrorKind::NotFound => continue,
                Ok(Err(source)) => {
                    // Worktree root: never emit `/` as an untracked marker — same
                    // contract as the timeout branch above.
                    if dir != workdir {
                        if !budget.try_take() {
                            break;
                        }
                        scan.untracked.push(directory_marker(&dir_rel));
                        let mut event = io_blocked_event(&dir_rel, &source);
                        event.absorbed = true;
                        if budget.try_take() {
                            scan.io_blocked.push(event);
                        }
                    } else if budget.try_take() {
                        scan.io_blocked.push(io_blocked_event(&dir_rel, &source));
                    }
                    continue;
                }
                Ok(Ok(listing)) => listing,
            };
        if listing.hit_cap {
            budget.mark_exhausted();
        }
        if listing.timed_out {
            if !budget.try_take() {
                break;
            }
            scan.io_blocked.push(io_timeout_event(&dir_rel));
        } else if let Some((kind, raw_os)) = listing.error_kinds.first().copied() {
            let source = crate::command::status_io_worker::io_from_wire(kind, raw_os);
            if !budget.try_take() {
                break;
            }
            scan.io_blocked.push(io_blocked_event(&dir_rel, &source));
        }
        // Validate the directory's own rules before tracked files can bypass
        // matching. A context is shared by all children, so pure matching never
        // submits another filesystem task or rediscovers ancestor/config paths.
        let ignore = util::directory_ignore_context_bounded(workdir, &dir);
        if listing.entries.is_empty()
            && let Err(source) = &ignore
            && budget.try_take()
        {
            scan.io_blocked.push(io_blocked_event(&dir_rel, source));
        }
        for dirent in listing.entries {
            if budget.is_bounded() && budget.remaining_traversal() == 0 {
                budget.mark_exhausted();
                break;
            }
            let name = crate::command::status_io_worker::dirent_os(&dirent.name);
            if name == OsStr::new(util::ROOT_DIR) || name == OsStr::new(util::GIT_DIR) {
                continue;
            }
            if !budget.try_visit() {
                break;
            }

            let path = dir.join(&name);
            let entry_rel = path.strip_prefix(workdir).unwrap_or(&path).to_path_buf();
            let file_type =
                match crate::command::status_io_worker::deadline_dirent_kind(&path, &dirent) {
                    Err(()) => {
                        if !budget.try_take() {
                            break;
                        }
                        scan.io_blocked.push(io_timeout_event(&entry_rel));
                        continue;
                    }
                    Ok(Err(source)) if source.kind() == io::ErrorKind::NotFound => continue,
                    Ok(Err(source)) => {
                        if !budget.try_take() {
                            break;
                        }
                        scan.io_blocked.push(io_blocked_event(&entry_rel, &source));
                        continue;
                    }
                    Ok(Ok(kind)) => kind,
                };
            let relative = path
                .strip_prefix(workdir)
                .map_err(|err| list_error(&dir, io::Error::other(err.to_string())))?
                .to_path_buf();
            if file_type.is_dir() {
                // Ignore pruning stays ahead of marker/open: an ignored
                // unreadable directory must not become `io_blocked`. After a
                // non-ignored decision, revalidate through the repo-root fd
                // before descending so a post-listing escape cannot poison
                // the walk.
                let ignored = match &ignore {
                    Ok(context) => context.is_ignored(&path, true),
                    Err(source) => {
                        if !budget.try_take() {
                            break;
                        }
                        scan.io_blocked.push(io_blocked_event(&entry_rel, source));
                        true
                    }
                };
                if ignored {
                    if include_ignored {
                        if !budget.try_take() {
                            break;
                        }
                        scan.ignored.push(directory_marker(&relative));
                    }
                    continue;
                }
                match crate::command::status_io_worker::deadline_marker_probe(&path) {
                    Err(()) => {
                        if !budget.try_take() {
                            break;
                        }
                        scan.untracked.push(directory_marker(&relative));
                        let mut event = io_timeout_event(&relative);
                        event.absorbed = true;
                        if budget.try_take() {
                            scan.io_blocked.push(event);
                        }
                        continue;
                    }
                    Ok(Err(source)) => {
                        if !budget.try_take() {
                            break;
                        }
                        scan.untracked.push(directory_marker(&relative));
                        let mut event = io_blocked_event(&relative, &source);
                        event.absorbed = true;
                        if budget.try_take() {
                            scan.io_blocked.push(event);
                        }
                        continue;
                    }
                    Ok(Ok(true)) => {
                        // Nested repository: never descend. Still report the
                        // outer leaf when it holds visible non-metadata files
                        // (metadata-only nests stay invisible under Normal).
                        if matches!(untracked_mode, UntrackedFiles::Normal)
                            && !include_ignored
                            && is_top_level_path(&relative)
                            && !tracked.has_descendant(&relative)
                        {
                            match untracked_dir_visibility(workdir, &path, budget) {
                                DirVisibility::HasVisibleFile => {
                                    if !budget.try_take() {
                                        break;
                                    }
                                    scan.untracked.push(directory_marker(&relative));
                                }
                                DirVisibility::Empty => {}
                                DirVisibility::BudgetExhausted => {
                                    budget.mark_exhausted();
                                    break;
                                }
                                DirVisibility::Blocked(error) => {
                                    if !budget.try_take() {
                                        break;
                                    }
                                    scan.untracked.push(directory_marker(&relative));
                                    let mut event = io_blocked_event(&relative, &error);
                                    event.absorbed = true;
                                    if budget.try_take() {
                                        scan.io_blocked.push(event);
                                    }
                                }
                            }
                        } else {
                            if !budget.try_take() {
                                break;
                            }
                            scan.untracked.push(directory_marker(&relative));
                        }
                        continue;
                    }
                    Ok(Ok(false)) => {}
                }
                if matches!(untracked_mode, UntrackedFiles::Normal)
                    && !include_ignored
                    && is_top_level_path(&relative)
                    && !tracked.has_descendant(&relative)
                {
                    match untracked_dir_visibility(workdir, &path, budget) {
                        DirVisibility::HasVisibleFile => {
                            if !budget.try_take() {
                                break;
                            }
                            scan.untracked.push(directory_marker(&relative));
                        }
                        DirVisibility::Empty => {}
                        DirVisibility::BudgetExhausted => {
                            budget.mark_exhausted();
                            break;
                        }
                        DirVisibility::Blocked(error) => {
                            if !budget.try_take() {
                                break;
                            }
                            scan.untracked.push(directory_marker(&relative));
                            let mut event = io_blocked_event(&relative, &error);
                            event.absorbed = true;
                            if budget.try_take() {
                                scan.io_blocked.push(event);
                            }
                        }
                    }
                    continue;
                }
                if budget.is_bounded() && pending_dirs.len() >= budget.remaining_traversal() {
                    budget.mark_exhausted();
                    break;
                }
                pending_dirs.push(path);
            } else if file_type.is_file() || file_type.is_symlink() {
                scan_file(
                    &mut scan,
                    workdir,
                    index,
                    tracked,
                    ScanEntry {
                        absolute: &path,
                        relative: &relative,
                    },
                    include_ignored,
                    ignore.as_ref().ok(),
                    budget,
                )?;
                if budget.is_exhausted() {
                    break;
                }
            }
        }
        if budget.is_exhausted() {
            break;
        }
    }

    Ok(scan)
}

#[allow(clippy::too_many_arguments)]
fn scan_file(
    scan: &mut WorkdirScan,
    workdir: &Path,
    index: &Index,
    tracked_paths: &TrackedPaths,
    entry: ScanEntry<'_>,
    include_ignored: bool,
    ignore: Option<&util::DirectoryIgnoreContext>,
    budget: &mut ScanPathBudget,
) -> Result<(), StatusError> {
    // §B.6.1: a non-UTF-8 name can never be an index entry (index paths are
    // UTF-8 strings), so it is untracked by construction — base `??`/ignored
    // classification proceeds on the raw path and the whole status must NOT
    // fail (rename candidacy is skipped separately with a warning).
    let relative = entry.relative;
    let tracked = match crate::utils::index_path::key_from_path(relative) {
        Some(file_str) => {
            index.tracked(&file_str, 0) || tracked_paths.same_file_case_alias(workdir, relative)
        }
        None => false,
    };
    let ignored = match ignore {
        Some(_) if tracked => return Ok(()),
        Some(context) => context.is_ignored(entry.absolute, false),
        None => {
            // Preserve partial results and the existing per-file timeout
            // taxonomy when a directory's ignore state is undecidable.
            if budget.try_take() {
                scan.io_blocked.push(io_timeout_event(relative));
            }
            false
        }
    };
    if ignored {
        if include_ignored && !tracked && budget.try_take() {
            scan.ignored.push(relative.to_path_buf());
        }
    } else if !tracked && budget.try_take() {
        scan.untracked.push(relative.to_path_buf());
    }
    Ok(())
}

/// Three-state answer for "does this untracked top-level directory hold a
/// visible (non-skip-listed, non-ignored) file?" — the git precondition
/// for showing the collapsed `dir/` marker (§B.3.3).
enum DirVisibility {
    HasVisibleFile,
    Empty,
    /// The directory could not be inspected; the caller reports the
    /// marker conservatively AND records an `io_blocked` event so the
    /// scan is never claimed complete.
    Blocked(io::Error),
    /// Bounded scan budget was exhausted before visibility could be proved.
    BudgetExhausted,
}

fn untracked_dir_visibility(
    workdir: &Path,
    dir: &Path,
    budget: &mut ScanPathBudget,
) -> DirVisibility {
    // WIO-01: listing runs in the killable worker and already carries
    // `file_type()`; ignore lookups stay in-process. A wide tree that
    // keeps yielding entries is not a hang — `read_dir` uses a
    // no-progress timeout inside the worker pool.
    let mut pending = vec![dir.to_path_buf()];
    let mut hit_any_cap = false;
    while let Some(current) = pending.pop() {
        let dir_limit = budget.remaining_traversal();
        if budget.is_bounded() && dir_limit == 0 {
            budget.mark_exhausted();
            return DirVisibility::BudgetExhausted;
        }
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listing = match crate::command::status_io_worker::deadline_read_dir(
            &current, dir_limit, &progress,
        ) {
            Err(()) => {
                return DirVisibility::Blocked(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "directory listing exceeded the status I/O deadline",
                ));
            }
            Ok(Err(error)) => return DirVisibility::Blocked(error),
            Ok(Ok(listing)) => listing,
        };
        if listing.hit_cap {
            hit_any_cap = true;
        }
        if listing.timed_out {
            return DirVisibility::Blocked(io::Error::new(
                io::ErrorKind::TimedOut,
                "directory listing exceeded the status I/O deadline",
            ));
        }
        if let Some((kind, raw_os)) = listing.error_kinds.first().copied() {
            return DirVisibility::Blocked(crate::command::status_io_worker::io_from_wire(
                kind, raw_os,
            ));
        }
        let ignore = match util::directory_ignore_context_bounded(workdir, &current) {
            Ok(context) => context,
            Err(_) => {
                // The bounded visibility probe historically maps undecidable
                // ignore state (read failure or deadline) to io_timeout.
                return DirVisibility::Blocked(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "ignore lookup exceeded the status I/O deadline",
                ));
            }
        };
        for dirent in listing.entries {
            let name = crate::command::status_io_worker::dirent_os(&dirent.name);
            if name == OsStr::new(util::ROOT_DIR) || name == OsStr::new(util::GIT_DIR) {
                continue;
            }
            if !budget.try_visit() {
                return DirVisibility::BudgetExhausted;
            }
            let path = current.join(&name);
            let file_type =
                match crate::command::status_io_worker::deadline_dirent_kind(&path, &dirent) {
                    Err(()) => {
                        return DirVisibility::Blocked(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "directory listing exceeded the status I/O deadline",
                        ));
                    }
                    Ok(Err(error)) => return DirVisibility::Blocked(error),
                    Ok(Ok(kind)) => kind,
                };
            if file_type.is_dir() {
                if ignore.is_ignored(&path, true) {
                    continue;
                }
                // Revalidate eligible directories through the repo-root fd before
                // descending; ignored paths were already pruned above.
                match crate::command::status_io_worker::deadline_marker_probe(&path) {
                    Err(()) => {
                        return DirVisibility::Blocked(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "directory revalidation exceeded the status I/O deadline",
                        ));
                    }
                    Ok(Err(error)) => return DirVisibility::Blocked(error),
                    Ok(Ok(true)) => continue, // nested metadata root — not visible content
                    Ok(Ok(false)) => {}
                }
                if budget.is_bounded() && pending.len() >= budget.remaining_traversal() {
                    budget.mark_exhausted();
                    return DirVisibility::BudgetExhausted;
                }
                pending.push(path);
                continue;
            }
            if ignore.is_ignored(&path, false) {
                continue;
            }
            if file_type.is_file() || file_type.is_symlink() {
                return DirVisibility::HasVisibleFile;
            }
        }
    }
    if hit_any_cap {
        budget.mark_exhausted();
        return DirVisibility::BudgetExhausted;
    }
    DirVisibility::Empty
}

fn list_error(path: &Path, source: io::Error) -> StatusError {
    StatusError::ListWorkdirFiles {
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slash_path(path: &Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    #[test]
    fn changes_to_current_directory_with_preserves_directory_markers() {
        #[cfg(windows)]
        let workdir = PathBuf::from(r"C:\Repo");
        #[cfg(not(windows))]
        let workdir = PathBuf::from("/repo");
        let cwd = workdir.join("sub");
        let projector = WorkdirPathProjector::from_parts(workdir, cwd);
        let changes = Changes {
            new: vec![PathBuf::from("dir/"), PathBuf::from("sub/nested/")],
            ..Changes::default()
        };

        let projected = changes_to_current_directory_with(changes, &projector);

        assert_eq!(projected.new.len(), 2);
        assert_eq!(slash_path(&projected.new[0]), "../dir/");
        assert_eq!(slash_path(&projected.new[1]), "nested/");
    }
}
