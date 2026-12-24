//! `libra apply` — apply a unified-diff or Git extended/binary patch to the
//! working tree and/or index, validate applicability (`--check`), or report
//! patch statistics (`--stat`, `--numstat`, `--summary`).
//!
//! Every target path is resolved via a single post-strip `--directory`
//! projection and safety-checked before any write; all sections are prepared
//! in memory first so a failing multi-file patch leaves zero partial writes.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use clap::Parser;
use serde::Serialize;

use crate::utils::{
    beneath,
    error::{CliError, CliResult, StableErrorCode},
    output::{OutputConfig, emit_json_data},
    util,
};

/// Hard cap on a patch input, matching the grit-gap plan's default.
pub(crate) const MAX_PATCH_BYTES: usize = 64 * 1024 * 1024;

/// Hard cumulative cap on decoded binary payloads, delta reconstructions, and
/// retained prepared output bytes across an entire multi-section patch.
pub(crate) const MAX_TOTAL_PATCH_DECODED_BYTES: usize = MAX_PATCH_BYTES;

/// Cumulative memory budget enforced across all sections of a patch for
/// inflated binary payloads, delta reconstructions, bounded blob reads, and
/// retained prepared output bytes under one unified total:
/// `decoded_bytes + retained_bytes <= limit`.
#[derive(Debug, Clone)]
struct PatchMemoryBudget {
    limit: usize,
    decoded_bytes: usize,
    retained_bytes: usize,
}

impl PatchMemoryBudget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            decoded_bytes: 0,
            retained_bytes: 0,
        }
    }

    fn total_used(&self) -> usize {
        self.decoded_bytes.saturating_add(self.retained_bytes)
    }

    fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.total_used())
    }

    fn remaining_decoded(&self) -> usize {
        self.remaining()
    }

    #[cfg(test)]
    fn remaining_retained(&self) -> usize {
        self.remaining()
    }

    fn check_decoded_fits(&self, bytes: u64, what: &str) -> Result<(), String> {
        let add = usize::try_from(bytes).map_err(|_| self.limit_error(what))?;
        let next = self
            .decoded_bytes
            .checked_add(self.retained_bytes)
            .and_then(|total| total.checked_add(add))
            .ok_or_else(|| self.limit_error(what))?;
        if next > self.limit {
            return Err(self.limit_error(what));
        }
        Ok(())
    }

    fn charge_decoded(&mut self, bytes: u64, what: &str) -> Result<(), String> {
        let add = usize::try_from(bytes).map_err(|_| self.limit_error(what))?;
        let next_decoded = self
            .decoded_bytes
            .checked_add(add)
            .ok_or_else(|| self.limit_error(what))?;
        let next_total = next_decoded
            .checked_add(self.retained_bytes)
            .ok_or_else(|| self.limit_error(what))?;
        if next_total > self.limit {
            return Err(self.limit_error(what));
        }
        self.decoded_bytes = next_decoded;
        Ok(())
    }

    /// Check that allocating `additional_live` transient bytes while all
    /// currently decoded and retained buffers remain live stays within `limit`.
    fn check_live_fits(&self, additional_live: usize, what: &str) -> Result<(), String> {
        let next_total = self
            .decoded_bytes
            .checked_add(self.retained_bytes)
            .and_then(|total| total.checked_add(additional_live))
            .ok_or_else(|| self.limit_error(what))?;
        if next_total > self.limit {
            return Err(self.limit_error(what));
        }
        Ok(())
    }

    fn update_retained(&mut self, previous_len: usize, new_len: usize) -> Result<(), String> {
        let next_retained = self
            .retained_bytes
            .saturating_sub(previous_len)
            .checked_add(new_len)
            .ok_or_else(|| self.limit_error("cumulative prepared patch output"))?;
        let next_total = self
            .decoded_bytes
            .checked_add(next_retained)
            .ok_or_else(|| self.limit_error("cumulative prepared patch output"))?;
        if next_total > self.limit {
            return Err(self.limit_error("cumulative prepared patch output"));
        }
        self.retained_bytes = next_retained;
        Ok(())
    }

    fn limit_error(&self, what: &str) -> String {
        format!(
            "{what} exceeds the {} limit",
            format_budget_limit(self.limit)
        )
    }
}

fn format_budget_limit(limit: usize) -> String {
    if limit >= 1024 * 1024 && limit.is_multiple_of(1024 * 1024) {
        format!("{} MiB", limit / (1024 * 1024))
    } else {
        format!("{limit} bytes")
    }
}

/// A fully validated patch result. No worktree write happens while this value
/// is built, so a malformed or non-applicable multi-file patch fails before
/// touching its first target.
/// `(base, ours, theirs)` bytes for a three-way conflict.
/// Per-side content and optional Git file modes for a three-way conflict path
/// (index stages 1 = base, 2 = ours, 3 = theirs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConflictSides {
    pub(crate) base: Vec<u8>,
    pub(crate) ours: Vec<u8>,
    pub(crate) theirs: Vec<u8>,
    pub(crate) base_mode: Option<u32>,
    pub(crate) theirs_mode: Option<u32>,
}

/// `(target, new content, mode)` entry for staging into the index.
type StagedPatchEntry = (String, Option<Vec<u8>>, Option<u32>);

#[derive(Debug)]
pub(crate) struct PreparedPatch {
    workdir: PathBuf,
    files: Vec<PreparedFile>,
    /// PD-09 ③: targets whose three-way fallback left conflict markers
    /// in the prepared content. Empty on a clean preparation.
    conflicted: Vec<String>,
    /// Targets whose `--3way` fallback merged cleanly.
    clean_merges: Vec<String>,
    /// Conflict sides `(base, ours, theirs)` for unmerged index stages.
    conflict_sides: HashMap<String, ConflictSides>,
    /// Non-fatal whitespace diagnostic lines collected under `--whitespace=warn`
    /// or `--whitespace=fix`/`strip` (`SAA-01`).
    whitespace_warnings: Vec<String>,
}

#[derive(Debug)]
struct PreparedFile {
    target: String,
    /// Final bytes (`None` = the target is removed).
    content: Option<Vec<u8>>,
    permissions: Option<fs::Permissions>,
    /// PD-09 ②: git-mode override (`old mode`/`new mode`/`new file mode`
    /// headers). Applied after the content write; only the executable bit
    /// is honored (100755 vs 100644), matching the tracked-mode model.
    mode: Option<u32>,
    /// Pure mode-only update on an existing regular file (no content rewrite).
    mode_only: bool,
    /// Whether the section carried a decoded `GIT binary patch` payload.
    is_binary: bool,
}

/// Whitespace handling mode for the shared patch pipeline (`AM-10` / `SAA-01` / ADR-AP-03).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WhitespaceMode {
    #[default]
    Default,
    Nowarn,
    Warn,
    Fix,
    Strip,
    Error,
    ErrorAll,
}

impl WhitespaceMode {
    pub(crate) fn fixes_whitespace(self) -> bool {
        matches!(self, Self::Fix | Self::Strip)
    }
}

#[derive(Debug)]
pub(crate) enum PatchPreparationError {
    Invalid(String),
    DoesNotApply(String),
}

impl PreparedPatch {
    pub(crate) fn targets(&self) -> Vec<String> {
        self.files.iter().map(|file| file.target.clone()).collect()
    }

    pub(crate) fn whitespace_warnings(&self) -> &[String] {
        &self.whitespace_warnings
    }

    pub(crate) fn deleted_targets(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|file| file.content.is_none())
            .map(|file| file.target.clone())
            .collect()
    }

    pub(crate) fn non_conflicted_surviving_targets(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|file| {
                file.content.is_some() && !self.conflict_sides.contains_key(&file.target)
            })
            .map(|file| file.target.clone())
            .collect()
    }

    /// PD-09 ③: targets whose prepared content carries three-way
    /// conflict markers (the caller decides whether to write them and
    /// pause, or treat the patch as failed).
    pub(crate) fn conflicted(&self) -> &[String] {
        &self.conflicted
    }

    pub(crate) fn clean_merges(&self) -> &[String] {
        &self.clean_merges
    }

    pub(crate) fn conflict_sides(&self) -> &HashMap<String, ConflictSides> {
        &self.conflict_sides
    }

    /// Prepared results for index updates: `(target, new content, mode)`.
    /// `content == None` deletes the index entry.
    pub(crate) fn staged_entries(&self) -> Vec<StagedPatchEntry> {
        self.files
            .iter()
            .map(|file| (file.target.clone(), file.content.clone(), file.mode))
            .collect()
    }

    /// PD-09 ②: surviving targets whose git mode the patch changes.
    /// Callers that stage through the regular add path must ALSO apply
    /// these to the index — a mode-only flip has identical content, so
    /// the worktree-change scan alone would never re-stage it.
    pub(crate) fn mode_overrides(&self) -> Vec<(String, u32)> {
        self.files
            .iter()
            .filter(|file| file.content.is_some())
            .filter_map(|file| file.mode.map(|mode| (file.target.clone(), mode)))
            .collect()
    }

    /// Materialize every prepared result strictly relative to the pinned
    /// worktree root descriptor with no-follow semantics at every component.
    ///
    /// Already-applied deletions, overwrites, symlinks, chmods, and newly
    /// created parent directories are rolled back in reverse order if any
    /// target fails to materialize, so a failing multi-file patch leaves zero
    /// partial worktree mutations.
    pub(crate) fn write(self) -> Result<(), String> {
        self.write_with_rollback().map(|_| ())
    }

    /// Materialize every prepared result like [`Self::write`], returning a
    /// [`PatchWriteRollback`] handle so callers that perform follow-up steps
    /// (such as `apply --index` / `--3way` index staging) can also roll back
    /// the worktree if those follow-up steps fail.
    pub(crate) fn write_with_rollback(self) -> Result<PatchWriteRollback, String> {
        let root = beneath::open_root(&self.workdir)
            .map_err(|error| format!("failed to open working tree root: {error}"))?;
        let mut rollback = PatchWriteRollback::new(root)?;
        let (deletions, writes): (Vec<_>, Vec<_>) = self
            .files
            .into_iter()
            .partition(|file| file.content.is_none());
        let write_targets: HashSet<&Path> = writes
            .iter()
            .map(|file| Path::new(file.target.as_str()))
            .collect();

        let fail = |rollback: PatchWriteRollback,
                    error: String,
                    partial_parents: &[PathBuf]|
         -> Result<PatchWriteRollback, String> {
            for dir in partial_parents {
                let _ = beneath::remove_empty_dir_beneath(&rollback.root, dir);
            }
            match rollback.rollback() {
                Ok(()) => Err(error),
                Err(rb_err) => Err(format!("{error} (rollback failed: {rb_err})")),
            }
        };

        // Execute deletions BEFORE creations and modifications so
        // file-to-directory (`delete a`, `add a/b`, in either section order)
        // materializes cleanly. Prune empty parent directories BEFORE writes
        // ONLY when a pruned directory collides with a write target
        // (directory-to-file replacement `delete a/b`, `add a`), recording
        // every pruned directory in the undo log; defer all other empty-dir
        // pruning until after all writes succeed so a mid-write failure never
        // removes non-colliding parent directories at all.
        let mut colliding_removed_parents: Vec<PathBuf> = Vec::new();
        let mut deferred_removed_parents: Vec<PathBuf> = Vec::new();
        for file in deletions {
            let rel = Path::new(&file.target);
            let prior = match rollback.capture_prior_for_deletion(rel) {
                Ok(prior) => prior,
                Err(error) => return fail(rollback, error, &[]),
            };
            match beneath::remove_regular_file_beneath(&rollback.root, rel) {
                Ok(()) => {
                    if let Some(entry) = prior {
                        rollback.undo.push(entry);
                    }
                    if let Some(parent) = rel.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        if dir_collides_with_write(parent, &write_targets) {
                            colliding_removed_parents.push(parent.to_path_buf());
                        } else {
                            deferred_removed_parents.push(parent.to_path_buf());
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return fail(
                        rollback,
                        format!("failed to remove patched file '{}': {error}", file.target),
                        &[],
                    );
                }
            }
        }
        for dir in colliding_removed_parents {
            rollback.prune_empty_ancestors(dir);
        }

        for file in writes {
            let rel = Path::new(&file.target);
            let Some(content) = file.content else {
                continue;
            };
            // Symlink sections materialize as REAL symlinks whose target is
            // the patched content (git mode 120000).
            let is_symlink_write = file.mode.is_some_and(|mode| mode & 0o170000 == 0o120000);
            let prior =
                match rollback.capture_prior_for_write(rel, file.mode_only, is_symlink_write) {
                    Ok(prior) => prior,
                    Err(error) => return fail(rollback, error, &[]),
                };
            let partial_parents = match &prior {
                Some(PatchUndoEntry::Created {
                    created_parents, ..
                }) => created_parents.clone(),
                _ => Vec::new(),
            };

            if is_symlink_write {
                #[cfg(unix)]
                {
                    if let Err(error) =
                        beneath::create_symlink_beneath(&rollback.root, rel, &content)
                    {
                        return fail(
                            rollback,
                            format!("failed to create symlink '{}': {error}", file.target),
                            &partial_parents,
                        );
                    }
                    if let Some(entry) = prior {
                        rollback.undo.push(entry);
                    }
                    continue;
                }
                #[cfg(not(unix))]
                return fail(
                    rollback,
                    format!(
                        "symlink patch '{}' is not supported on this platform",
                        file.target
                    ),
                    &[],
                );
            }

            #[cfg(unix)]
            let unix_mode = Some(desired_unix_mode(file.permissions.as_ref(), file.mode));
            #[cfg(not(unix))]
            let unix_mode: Option<u32> = {
                let _ = (&file.permissions, file.mode);
                None
            };

            if file.mode_only {
                #[cfg(unix)]
                if let Some(mode) = unix_mode {
                    if let Err(error) =
                        beneath::chmod_regular_file_beneath(&rollback.root, rel, mode)
                    {
                        return fail(
                            rollback,
                            format!(
                                "failed to set mode on patched file '{}': {error}",
                                file.target
                            ),
                            &[],
                        );
                    }
                    if let Some(entry) = prior {
                        rollback.undo.push(entry);
                    }
                    continue;
                }
                #[cfg(not(unix))]
                {
                    if let Err(error) = beneath::chmod_regular_file_beneath(&rollback.root, rel, 0)
                    {
                        return fail(
                            rollback,
                            format!(
                                "failed to set mode on patched file '{}': {error}",
                                file.target
                            ),
                            &[],
                        );
                    }
                    if let Some(entry) = prior {
                        rollback.undo.push(entry);
                    }
                    continue;
                }
            }

            // Prepared content is canonical clean blob bytes; materialize
            // regular text files through the configured checkout conversion.
            let content = if file.is_binary {
                content
            } else {
                match crate::utils::worktree_conversion::smudge_worktree_bytes_beneath(
                    &self.workdir,
                    &rollback.root,
                    rel,
                    content,
                    crate::utils::worktree_conversion::current_eol_config(),
                ) {
                    Ok(smudged) => smudged,
                    Err(error) => {
                        return fail(
                            rollback,
                            format!(
                                "failed to convert line endings for patched file '{}': {error}",
                                file.target
                            ),
                            &partial_parents,
                        );
                    }
                }
            };

            if let Err(error) =
                beneath::write_regular_file_atomic_beneath(&rollback.root, rel, &content, unix_mode)
            {
                return fail(
                    rollback,
                    format!("failed to write patched file '{}': {error}", file.target),
                    &partial_parents,
                );
            }
            if let Some(entry) = prior {
                rollback.undo.push(entry);
            }
        }
        for dir in deferred_removed_parents {
            rollback.prune_empty_ancestors(dir);
        }
        Ok(rollback)
    }
}

fn dir_collides_with_write(dir: &Path, write_targets: &HashSet<&Path>) -> bool {
    let mut current = Some(dir);
    while let Some(path) = current {
        if path.as_os_str().is_empty() || path == Path::new(".") {
            break;
        }
        if write_targets.contains(path) {
            return true;
        }
        current = path.parent();
    }
    false
}

enum PatchUndoEntry {
    /// Target did not exist before the patch; remove it and prune any parent
    /// directories created by the write (deepest-first).
    Created {
        rel: PathBuf,
        created_parents: Vec<PathBuf>,
    },
    /// Empty parent directory removed after deleting its last child; recreate
    /// it (preserving Unix mode) before restoring deleted children beneath it.
    RemovedDir {
        rel: PathBuf,
        unix_mode: Option<u32>,
    },
    /// Target was a regular file before the patch (deleted or overwritten).
    RegularFile {
        rel: PathBuf,
        backup_path: PathBuf,
        unix_mode: Option<u32>,
        replaced_with_symlink: bool,
    },
    /// Target was a symlink before the patch (Unix).
    #[cfg(unix)]
    Symlink { rel: PathBuf, target: Vec<u8> },
    /// Target underwent a mode-only chmod; restore its prior Unix mode.
    #[cfg(unix)]
    ModeOnly { rel: PathBuf, unix_mode: u32 },
}

/// Disk-backed undo log for [`PreparedPatch::write_with_rollback`].
///
/// Every backup read and rollback restore operates strictly relative to the
/// pinned worktree `root` descriptor via no-follow `beneath` primitives.
pub(crate) struct PatchWriteRollback {
    _backup_dir: tempfile::TempDir,
    root: fs::File,
    undo: Vec<PatchUndoEntry>,
    next_backup_seq: usize,
}

impl PatchWriteRollback {
    fn new(root: fs::File) -> Result<Self, String> {
        let backup_dir = tempfile::tempdir().map_err(|error| {
            format!("failed to create rollback backup directory for apply: {error}")
        })?;
        Ok(Self {
            _backup_dir: backup_dir,
            root,
            undo: Vec::new(),
            next_backup_seq: 0,
        })
    }

    fn prune_empty_ancestors(&mut self, mut dir: PathBuf) {
        while !dir.as_os_str().is_empty() && dir != Path::new(".") {
            let Ok(meta) = beneath::lstat_beneath(&self.root, &dir) else {
                break;
            };
            if !meta.is_dir || meta.is_symlink {
                break;
            }
            #[cfg(unix)]
            let unix_mode = Some(meta.mode & 0o7777);
            #[cfg(not(unix))]
            let unix_mode = None;
            if beneath::remove_empty_dir_beneath(&self.root, &dir).is_err() {
                break;
            }
            self.undo.push(PatchUndoEntry::RemovedDir {
                rel: dir.clone(),
                unix_mode,
            });
            if !dir.pop() {
                break;
            }
        }
    }

    fn backup_regular_file(&mut self, rel: &Path) -> Result<(PathBuf, Option<u32>), String> {
        const MAX_ROLLBACK_BACKUP_FILE_BYTES: u64 = 256 * 1024 * 1024;
        let src = beneath::open_file_beneath_blocking(&self.root, rel).map_err(|error| {
            format!(
                "failed to open '{}' for rollback backup before apply: {error}",
                rel.display()
            )
        })?;
        let src_meta = src.metadata().map_err(|error| {
            format!(
                "failed to inspect '{}' for rollback backup before apply: {error}",
                rel.display()
            )
        })?;
        if src_meta.len() > MAX_ROLLBACK_BACKUP_FILE_BYTES {
            return Err(format!(
                "cannot back up '{}' before apply: file size ({} bytes) exceeds rollback safety limit",
                rel.display(),
                src_meta.len()
            ));
        }
        #[cfg(unix)]
        let unix_mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(src_meta.permissions().mode() & 0o7777)
        };
        #[cfg(not(unix))]
        let unix_mode = {
            let _ = &src_meta;
            None
        };
        let backup_path = self
            ._backup_dir
            .path()
            .join(format!("u-{}", self.next_backup_seq));
        self.next_backup_seq += 1;
        let mut dst = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_path)
            .map_err(|error| {
                format!(
                    "failed to create rollback backup for '{}': {error}",
                    rel.display()
                )
            })?;
        let mut limited = src.take(MAX_ROLLBACK_BACKUP_FILE_BYTES.saturating_add(1));
        let copied = io::copy(&mut limited, &mut dst).map_err(|error| {
            format!(
                "failed to stream rollback backup for '{}': {error}",
                rel.display()
            )
        })?;
        if copied > MAX_ROLLBACK_BACKUP_FILE_BYTES {
            return Err(format!(
                "cannot back up '{}' before apply: file grew beyond rollback safety limit",
                rel.display()
            ));
        }
        Ok((backup_path, unix_mode))
    }

    fn capture_prior_for_deletion(&mut self, rel: &Path) -> Result<Option<PatchUndoEntry>, String> {
        match beneath::lstat_beneath(&self.root, rel) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!(
                "failed to inspect '{}' before removal: {error}",
                rel.display()
            )),
            Ok(meta) if meta.is_file && !meta.is_symlink => {
                let (backup_path, unix_mode) = self.backup_regular_file(rel)?;
                Ok(Some(PatchUndoEntry::RegularFile {
                    rel: rel.to_path_buf(),
                    backup_path,
                    unix_mode,
                    replaced_with_symlink: false,
                }))
            }
            // Non-regular entries (symlinks, directories, specials) are not
            // backed up here; `remove_regular_file_beneath` will reject them
            // before mutating disk.
            Ok(_) => Ok(None),
        }
    }

    fn capture_prior_for_write(
        &mut self,
        rel: &Path,
        is_mode_only: bool,
        creating_symlink: bool,
    ) -> Result<Option<PatchUndoEntry>, String> {
        match beneath::lstat_beneath(&self.root, rel) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if is_mode_only {
                    return Ok(None);
                }
                let created_parents = missing_ancestor_dirs(&self.root, rel);
                Ok(Some(PatchUndoEntry::Created {
                    rel: rel.to_path_buf(),
                    created_parents,
                }))
            }
            Err(error) => Err(format!(
                "failed to inspect '{}' before apply write: {error}",
                rel.display()
            )),
            Ok(meta) => {
                #[cfg(unix)]
                if is_mode_only {
                    if meta.is_file && !meta.is_symlink {
                        return Ok(Some(PatchUndoEntry::ModeOnly {
                            rel: rel.to_path_buf(),
                            unix_mode: meta.mode & 0o7777,
                        }));
                    }
                    return Ok(None);
                }
                #[cfg(not(unix))]
                if is_mode_only {
                    return Ok(None);
                }

                #[cfg(unix)]
                if meta.is_symlink {
                    let target =
                        beneath::read_symlink_beneath(&self.root, rel).map_err(|error| {
                            format!(
                                "failed to read symlink '{}' before apply write: {error}",
                                rel.display()
                            )
                        })?;
                    return Ok(Some(PatchUndoEntry::Symlink {
                        rel: rel.to_path_buf(),
                        target,
                    }));
                }

                if meta.is_file && !meta.is_symlink {
                    let (backup_path, unix_mode) = self.backup_regular_file(rel)?;
                    Ok(Some(PatchUndoEntry::RegularFile {
                        rel: rel.to_path_buf(),
                        backup_path,
                        unix_mode,
                        replaced_with_symlink: creating_symlink,
                    }))
                } else {
                    Ok(None)
                }
            }
        }
    }

    pub(crate) fn rollback(self) -> Result<(), String> {
        let mut errors = Vec::new();
        for entry in self.undo.into_iter().rev() {
            match entry {
                PatchUndoEntry::Created {
                    rel,
                    created_parents,
                } => {
                    match beneath::remove_file_or_symlink_beneath(&self.root, &rel) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => errors.push(format!(
                            "failed to remove created target '{}': {error}",
                            rel.display()
                        )),
                    }
                    for dir in created_parents {
                        match beneath::remove_empty_dir_beneath(&self.root, &dir) {
                            Ok(()) => {}
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                                ) => {}
                            Err(error) => errors.push(format!(
                                "failed to remove created directory '{}': {error}",
                                dir.display()
                            )),
                        }
                    }
                }
                PatchUndoEntry::RemovedDir { rel, unix_mode } => {
                    if let Err(error) = beneath::ensure_dir_beneath(&self.root, &rel, unix_mode) {
                        errors.push(format!(
                            "failed to restore removed directory '{}': {error}",
                            rel.display()
                        ));
                    }
                }
                PatchUndoEntry::RegularFile {
                    rel,
                    backup_path,
                    unix_mode,
                    replaced_with_symlink,
                } => {
                    if replaced_with_symlink
                        && let Ok(meta) = beneath::lstat_beneath(&self.root, &rel)
                        && meta.is_symlink
                        && let Err(error) =
                            beneath::remove_file_or_symlink_beneath(&self.root, &rel)
                    {
                        errors.push(format!(
                            "failed to unlink replacement symlink '{}' during rollback: {error}",
                            rel.display()
                        ));
                        continue;
                    }
                    match fs::File::open(&backup_path) {
                        Ok(mut backup_file) => {
                            if let Err(error) =
                                beneath::write_regular_file_atomic_beneath_from_reader(
                                    &self.root,
                                    &rel,
                                    &mut backup_file,
                                    unix_mode,
                                )
                            {
                                errors.push(format!(
                                    "failed to restore '{}': {error}",
                                    rel.display()
                                ));
                            }
                        }
                        Err(error) => errors.push(format!(
                            "failed to open rollback backup for '{}': {error}",
                            rel.display()
                        )),
                    }
                }
                #[cfg(unix)]
                PatchUndoEntry::Symlink { rel, target } => {
                    if let Err(error) = beneath::create_symlink_beneath(&self.root, &rel, &target) {
                        errors.push(format!(
                            "failed to restore symlink '{}': {error}",
                            rel.display()
                        ));
                    }
                }
                #[cfg(unix)]
                PatchUndoEntry::ModeOnly { rel, unix_mode } => {
                    if let Err(error) =
                        beneath::chmod_regular_file_beneath(&self.root, &rel, unix_mode)
                    {
                        errors.push(format!(
                            "failed to restore mode on '{}': {error}",
                            rel.display()
                        ));
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

/// Return ancestor directories of `rel` that do not yet exist beneath `root`,
/// ordered deepest-first so rollback can prune only newly-created directories.
fn missing_ancestor_dirs(root: &fs::File, rel: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = rel.parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || dir == Path::new(".") {
            break;
        }
        match beneath::lstat_beneath(root, dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(dir.to_path_buf());
                current = dir.parent();
            }
            _ => break,
        }
    }
    missing
}

/// Compute the final Unix file mode for a regular file, honoring preserved
/// permissions, the process umask for brand-new files, and git executable bit
/// overrides (`100755` vs `100644`).
#[cfg(unix)]
fn desired_unix_mode(permissions: Option<&fs::Permissions>, git_mode: Option<u32>) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    let base = match permissions {
        Some(perms) => perms.mode() & 0o7777,
        None => {
            let executable = git_mode.is_some_and(|mode| mode & 0o111 != 0);
            let raw = if executable { 0o777 } else { 0o666 };
            raw & !process_umask()
        }
    };
    match git_mode {
        Some(mode) if mode & 0o111 != 0 => base | 0o111,
        Some(_) => base & !0o111,
        None => base,
    }
}

/// Read the process umask without changing it (set-and-restore, the
/// only portable POSIX read).
#[cfg(unix)]
fn process_umask() -> u32 {
    // INVARIANT: umask(2) cannot fail; the immediate restore keeps the
    // process value unchanged.
    unsafe {
        let current = libc::umask(0);
        libc::umask(current);
        current as u32
    }
}

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const APPLY_EXAMPLES: &str = "\
EXAMPLES:
    libra apply fix.patch                   Apply a patch to the working tree
    libra apply --check fix.patch           Check whether a patch applies cleanly
    libra apply -p0 fix.patch               Do not strip a leading path component
    libra apply -R fix.patch                Reverse-apply a patch
    libra apply --stat fix.patch            Show a diffstat instead of applying
    libra apply --3way --index fix.patch    Three-way fallback, then stage the result
    cat fix.patch | libra apply --check     Read the patch from stdin
    libra --json apply --check fix.patch    Structured { applies, files }";

/// Apply a unified-diff patch to the working tree (Git's `git apply`).
#[derive(Parser, Debug)]
#[command(after_help = APPLY_EXAMPLES)]
pub struct ApplyArgs {
    /// Validate that the patch applies without writing anything.
    #[clap(long)]
    pub check: bool,

    /// Show a diffstat of the patch and exit without applying.
    #[clap(long)]
    pub stat: bool,

    /// Show a machine-readable `insertions\tdeletions\tpath` report and exit
    /// without applying.
    #[clap(long)]
    pub numstat: bool,

    /// Show a create/delete/mode-change summary and exit without applying.
    #[clap(long)]
    pub summary: bool,

    /// Apply even when `--check` or a report flag (`--stat`/`--numstat`/`--summary`)
    /// is present: print any requested report and apply (`--apply` overrides `--check`).
    #[clap(long)]
    pub apply: bool,

    /// Accept binary patches (Git compatibility no-op; binary payloads are
    /// always parsed and applied when present).
    #[clap(long)]
    pub binary: bool,

    /// Accept binary patches (Git compatibility no-op alias for `--binary`;
    /// binary payloads are always parsed and applied when present).
    #[clap(long = "allow-binary-replacement")]
    pub allow_binary_replacement: bool,

    /// Do not trust the line counts in hunk headers; recount them from the
    /// actual hunk body lines and allow pure-context no-op hunks.
    #[clap(long)]
    pub recount: bool,

    /// Apply the patch in reverse (swap old/new sides).
    #[clap(short = 'R', long = "reverse")]
    pub reverse: bool,

    /// Fall back to a three-way merge when a text hunk does not apply
    /// cleanly, using the patch's `index` blobs as the base.
    #[clap(long = "3way")]
    pub three_way: bool,

    /// Update the index (stage the patched paths) after writing; requires the
    /// working tree to match the index for every touched path.
    #[clap(long = "index")]
    pub index: bool,

    /// Update only the index; leave the working tree untouched.
    #[clap(long)]
    pub cached: bool,

    /// Only apply sections whose target path matches one of these patterns.
    #[clap(long = "include", value_name = "PATH")]
    pub include: Vec<String>,

    /// Skip sections whose target path matches one of these patterns.
    #[clap(long = "exclude", value_name = "PATH")]
    pub exclude: Vec<String>,

    /// Prepend a normalized relative directory to every patched path after `-p<n>` stripping.
    #[clap(long = "directory", value_name = "DIR")]
    pub directory: Option<String>,

    /// Action to take when a patch introduces whitespace errors
    /// (`nowarn`, `warn`, `fix`, `strip`, `error`, or `error-all`).
    #[clap(long = "whitespace", value_name = "ACTION")]
    pub whitespace: Option<String>,

    /// Strip `<n>` leading path components from each patched path (like
    /// `git apply -p<n>`; default 1).
    #[clap(short = 'p', value_name = "N", default_value_t = 1)]
    pub strip: u32,

    /// Patch files to read; if none are given, the patch is read from stdin.
    #[clap(value_name = "PATCH")]
    pub patches: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ApplyOutput {
    /// Whether the whole patch applies cleanly.
    applies: bool,
    /// The target paths the patch touches.
    files: Vec<String>,
    /// Whether the working tree was written (false for `--check`/`--stat`).
    applied: bool,
}

fn parse_apply_whitespace_option(raw: &str) -> Result<WhitespaceMode, String> {
    match raw {
        "nowarn" => Ok(WhitespaceMode::Nowarn),
        "warn" => Ok(WhitespaceMode::Warn),
        "fix" => Ok(WhitespaceMode::Fix),
        "strip" => Ok(WhitespaceMode::Strip),
        "error" => Ok(WhitespaceMode::Error),
        "error-all" => Ok(WhitespaceMode::ErrorAll),
        other => Err(format!("unrecognized whitespace option '{other}'")),
    }
}

async fn resolve_apply_whitespace_mode(cli: Option<&str>) -> CliResult<WhitespaceMode> {
    if let Some(raw) = cli {
        return parse_apply_whitespace_option(raw).map_err(|msg| {
            CliError::command_usage(msg).with_stable_code(StableErrorCode::CliInvalidArguments)
        });
    }
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "apply.whitespace",
    )
    .await
    {
        Ok(Some(raw)) => parse_apply_whitespace_option(raw.trim()).map_err(|msg| {
            CliError::fatal(msg)
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        }),
        Ok(None) => Ok(WhitespaceMode::Default),
        Err(err) => Err(CliError::fatal(format!(
            "failed to read config 'apply.whitespace': {err:#}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

pub async fn execute(args: ApplyArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Exit 0 when the patch applies, 1 when it does not, 128 on
/// errors (not a repo, unreadable/oversized/malformed patch, or an unsafe
/// target path).
pub async fn execute_safe(args: ApplyArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let usage_error = |message: String| {
        CliError::fatal(message)
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    };
    let map_parse_error = |message: String| -> CliError {
        let is_git_apply_error = message.starts_with("corrupt patch at ")
            || message.starts_with("corrupt binary patch at ")
            || message.starts_with("unrecognized binary patch at ")
            || (message.starts_with("new file ") && message.ends_with(" depends on old contents"));
        if is_git_apply_error {
            let json_forced = matches!(
                std::env::var(crate::utils::error::LIBRA_ERROR_JSON_ENV).as_deref(),
                Ok("1" | "true" | "yes" | "on" | "always")
            );
            if output.is_json() || json_forced {
                CliError::failure(message)
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            } else {
                eprintln!("error: {message}");
                CliError::silent_exit(128)
            }
        } else {
            usage_error(message)
        }
    };

    if args.cached && args.index {
        return Err(usage_error(
            "--cached and --index are incompatible".to_string(),
        ));
    }

    let whitespace_mode = resolve_apply_whitespace_mode(args.whitespace.as_deref()).await?;

    // Git compatibility no-op switches (ADR-AP-05): binary payloads are always
    // parsed with full literal/delta, preimage, size, and path-safety checks.
    let _ = (args.binary, args.allow_binary_replacement);

    let directory = normalize_optional_directory(args.directory.as_deref()).map_err(usage_error)?;

    let named_patches = read_patches(&args.patches).map_err(usage_error)?;
    let patch_source_label = if named_patches.len() == 1 {
        named_patches[0].source.clone()
    } else {
        "patch".to_string()
    };
    let mut patch_text = preprocess_named_patches_pipeline(
        &named_patches,
        args.strip,
        args.recount,
        WhitespaceMode::Default,
    )
    .map_err(map_parse_error)?;
    let workdir = util::working_dir();

    let filter_rules = ordered_filter_rules();
    patch_text =
        filter_patch_sections(&patch_text, &filter_rules, args.strip, directory.as_deref())
            .map_err(map_parse_error)?;

    // Everything was filtered out: Git succeeds without output or writes.
    if patch_text.trim().is_empty() {
        if output.is_json() {
            emit_json_data(
                "apply",
                &ApplyOutput {
                    applies: true,
                    files: Vec::new(),
                    applied: false,
                },
                output,
            )?;
        }
        return Ok(());
    }

    // `--index` requires the working tree to match the index for every path
    // the patch touches (Git checks this before attempting the hunks).
    if args.index {
        let filemode = crate::internal::config::core_file_mode().await?;
        let targets = patch_targets_with_directory(&patch_text, args.strip, directory.as_deref())
            .map_err(map_parse_error)?;
        ensure_paths_match_index(&targets, filemode).map_err(usage_error)?;
    }

    if args.reverse {
        patch_text = reverse_patch_text(&patch_text, args.strip).map_err(map_parse_error)?;
    }

    let has_report = args.stat || args.numstat || args.summary;
    // `--apply` overrides `--check` and report-only flags (ADR-AP-04 / AP-11).
    let should_apply = if args.apply {
        true
    } else {
        !args.check && !has_report
    };
    let should_check = args.check || should_apply;

    let report = if has_report {
        let mut report = String::new();
        if args.stat {
            report.push_str(
                &format_apply_stat(&patch_text, args.strip, directory.as_deref())
                    .map_err(map_parse_error)?,
            );
        }
        if args.numstat {
            report.push_str(
                &format_apply_numstat(&patch_text, args.strip, directory.as_deref())
                    .map_err(map_parse_error)?,
            );
        }
        if args.summary {
            report.push_str(
                &format_apply_summary(&patch_text, args.strip, directory.as_deref())
                    .map_err(map_parse_error)?,
            );
        }
        Some(report)
    } else {
        None
    };

    if !should_check {
        let files = patch_targets_with_directory(&patch_text, args.strip, directory.as_deref())
            .map_err(usage_error)?;
        if output.is_json() {
            emit_json_data(
                "apply",
                &ApplyOutput {
                    applies: true,
                    files,
                    applied: false,
                },
                output,
            )?;
        } else if let Some(report) = report {
            print!("{report}");
        }
        return Ok(());
    }

    let effective_ws = match whitespace_mode {
        WhitespaceMode::Default => {
            if should_apply {
                WhitespaceMode::Warn
            } else {
                WhitespaceMode::Nowarn
            }
        }
        other => other,
    };
    let base_ws_rule = if effective_ws != WhitespaceMode::Nowarn {
        crate::command::diff::options::configured_core_whitespace()
            .await
            .map_err(|err| CliError::from(err).with_exit_code(128))?
    } else {
        crate::command::diff::options::WhitespaceRule::default()
    };
    let ws_issues = if effective_ws != WhitespaceMode::Nowarn {
        scan_patch_whitespace_issues_with_rules(
            &patch_text,
            args.strip,
            directory.as_deref(),
            base_ws_rule,
            &patch_source_label,
        )
        .map_err(map_parse_error)?
    } else {
        Vec::new()
    };
    let apply_patch_text = if should_apply && effective_ws.fixes_whitespace() {
        Cow::Owned(
            fix_patch_whitespace_with_rules(
                &patch_text,
                args.strip,
                directory.as_deref(),
                base_ws_rule,
            )
            .map_err(map_parse_error)?,
        )
    } else {
        Cow::Borrowed(patch_text.as_str())
    };
    let prepare_ws_mode = if should_apply {
        effective_ws
    } else {
        WhitespaceMode::Default
    };

    let cached_index = if args.cached {
        let index_path = crate::utils::path::index();
        Some(
            git_internal::internal::index::Index::load(&index_path)
                .map_err(|error| CliError::fatal(format!("failed to load the index: {error}")))?,
        )
    } else {
        None
    };
    let prepared = match prepare_patch_for_apply_inner(
        apply_patch_text.as_ref(),
        args.strip,
        &workdir,
        args.three_way,
        directory.as_deref(),
        cached_index.as_ref(),
        prepare_ws_mode,
        base_ws_rule,
    ) {
        Ok(prepared) => prepared,
        Err(PatchPreparationError::DoesNotApply(detail)) => {
            let files = patch_targets_with_directory(&patch_text, args.strip, directory.as_deref())
                .map_err(usage_error)?;
            // Git reports the first non-applying hunk and exits 1 without
            // touching the worktree.
            eprintln!("error: {detail}");
            if output.is_json() {
                emit_json_data(
                    "apply",
                    &ApplyOutput {
                        applies: false,
                        files,
                        applied: false,
                    },
                    output,
                )?;
            }
            return Err(CliError::silent_exit(1));
        }
        Err(PatchPreparationError::Invalid(message)) => return Err(usage_error(message)),
    };
    let files = prepared.targets();
    if should_apply {
        let guard_paths: Vec<&str> = files.iter().map(String::as_str).collect();
        libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &guard_paths).await?;
    }

    if !ws_issues.is_empty()
        && matches!(
            effective_ws,
            WhitespaceMode::Error | WhitespaceMode::ErrorAll
        )
    {
        let count = ws_issues.len();
        let noun = if count == 1 { "line adds" } else { "lines add" };
        let max_items = if effective_ws == WhitespaceMode::Error {
            Some(5)
        } else {
            None
        };
        let diag_lines = format_whitespace_diagnostics(
            &ws_issues,
            max_items,
            format!("error: {count} {noun} whitespace errors."),
        );
        if output.is_json() {
            return Err(CliError::fatal(diag_lines.join("\n"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        for line in diag_lines {
            eprintln!("{line}");
        }
        return Err(CliError::silent_exit(128));
    }

    if !ws_issues.is_empty() && !output.is_json() && !output.quiet {
        let count = ws_issues.len();
        let summary = if should_apply && effective_ws.fixes_whitespace() {
            let line_noun = if count == 1 { "line" } else { "lines" };
            format!("warning: {count} {line_noun} applied after fixing whitespace errors.")
        } else {
            let noun = if count == 1 { "line adds" } else { "lines add" };
            format!("warning: {count} {noun} whitespace errors.")
        };
        for line in format_whitespace_diagnostics(&ws_issues, Some(5), summary) {
            eprintln!("{line}");
        }
    }

    if !should_apply {
        if output.is_json() {
            emit_json_data(
                "apply",
                &ApplyOutput {
                    applies: true,
                    files,
                    applied: false,
                },
                output,
            )?;
        } else if let Some(report) = report {
            print!("{report}");
        }
        return Ok(());
    }

    if !output.is_json()
        && let Some(report) = report
    {
        print!("{report}");
    }

    let conflicted = prepared.conflicted().to_vec();
    let clean_merges = prepared.clean_merges().to_vec();
    let conflict_side_map = prepared.conflict_sides().clone();
    // `--3way` implies `--index` (Git stages the merged result), but only an
    // explicit `--index` requires the worktree to match the index first.
    let implied_index = args.three_way && !args.cached;
    if args.cached {
        // `--cached` writes the new blobs into the index only.
        stage_prepared_index(&prepared)?;
    } else {
        let staged_entries = if args.index || implied_index {
            prepared.staged_entries()
        } else {
            Vec::new()
        };
        let rollback = prepared.write_with_rollback().map_err(usage_error)?;
        if (args.index || implied_index)
            && let Err(stage_err) =
                stage_applied_worktree_index_atomic(&staged_entries, &conflict_side_map)
        {
            match stage_err {
                StageAppliedIndexError::BeforeIndexReplace(mut err) => {
                    // The on-disk index was never replaced, so rolling back
                    // the worktree restores both worktree and index to their
                    // exact pre-apply state without touching concurrent
                    // staging.
                    if let Err(rb_err) = rollback.rollback() {
                        err = err.with_hint(format!(
                            "worktree rollback after index staging failure also failed: {rb_err}"
                        ));
                    }
                    return Err(err);
                }
                StageAppliedIndexError::AfterIndexReplace(err) => {
                    // `index_path` was already atomically replaced with the
                    // applied patch and only the post-replace epoch sidecar
                    // step failed; leave the worktree in sync with the
                    // committed index instead of desynchronizing them.
                    return Err(err.with_hint(
                        "the patch was written to the working tree and index, but updating the index epoch sidecar failed; run 'libra status' to verify repository state",
                    ));
                }
            }
        }
    }
    if args.three_way {
        for target in &clean_merges {
            eprintln!("Applied patch to '{target}' cleanly.");
        }
    }

    if output.is_json() {
        emit_json_data(
            "apply",
            &ApplyOutput {
                applies: true,
                files,
                applied: true,
            },
            output,
        )?;
    } else if !conflicted.is_empty() {
        eprintln!(
            "Applied patch with conflicts in: {} (resolve the markers)",
            conflicted.join(", ")
        );
    }

    if conflicted.is_empty() {
        Ok(())
    } else {
        // Git exits 1 when the three-way fallback leaves conflicts.
        Err(CliError::silent_exit(1))
    }
}

/// Return `true` when a patch path is absolute or rooted on the host platform.
#[cfg(windows)]
fn is_absolute_or_rooted_patch_path(path: &str) -> bool {
    path.starts_with('/')
        || Path::new(path).is_absolute()
        || path.starts_with('\\')
        || matches!(
            Path::new(path).components().next(),
            Some(Component::Prefix(_) | Component::RootDir)
        )
}

/// Return `true` when a patch path is absolute or rooted on the host platform.
#[cfg(not(windows))]
fn is_absolute_or_rooted_patch_path(path: &str) -> bool {
    path.starts_with('/') || Path::new(path).is_absolute()
}

/// Normalize a `--directory` value following Git's `option_parse_directory`
/// (`apply.c`): reject NUL bytes, absolute paths, and leading `..` escapes,
/// while collapsing trailing `/`, leading `./`, repeated `//`, internal `/./`,
/// and resolvable `a/../b` segments.
fn normalize_directory(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err(format!("unable to normalize directory '{raw}'"));
    }
    if is_absolute_or_rooted_patch_path(raw) {
        return Err(format!(
            "unable to normalize directory '{raw}': path must be relative"
        ));
    }
    let mut stack: Vec<&str> = Vec::new();
    for component in raw.split('/') {
        match component {
            "" | "." => continue,
            ".." => {
                if stack.pop().is_none() {
                    return Err(format!("unable to normalize directory '{raw}'"));
                }
            }
            other => stack.push(other),
        }
    }
    Ok(stack.join("/"))
}

/// Normalize an optional `--directory` argument once, returning `Ok(None)` when
/// absent or normalized to empty.
pub(crate) fn normalize_optional_directory(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw {
        Some(dir) => {
            let normalized = normalize_directory(dir)?;
            Ok((!normalized.is_empty()).then_some(normalized))
        }
        None => Ok(None),
    }
}

/// Project a `-p<n>`-stripped path under a normalized `--directory` (ADR-AP-01).
/// Intentionally concatenates without re-normalizing `..`/`.` in `target` so
/// downstream `resolve_safe` / `validate_patch_target` still rejects any
/// non-canonical or escaping patch target.
fn project_target(target: String, directory: Option<&str>) -> String {
    match directory {
        Some(dir) if !dir.is_empty() => format!("{dir}/{target}"),
        _ => target,
    }
}

struct ParsedHunkHeader<'a> {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    tail: &'a str,
}

fn parse_hunk_range(token: &str, prefix: char) -> Result<(usize, usize), String> {
    let rest = token
        .strip_prefix(prefix)
        .ok_or_else(|| format!("malformed hunk range '{token}'"))?;
    match rest.split_once(',') {
        Some((start_str, count_str)) => {
            let start = start_str
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk start '{start_str}' in '{token}'"))?;
            let count = count_str
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk count '{count_str}' in '{token}'"))?;
            Ok((start, count))
        }
        None => {
            let start = rest
                .parse::<usize>()
                .map_err(|_| format!("invalid hunk start '{rest}' in '{token}'"))?;
            Ok((start, 1))
        }
    }
}

fn parse_hunk_header(line: &str) -> Result<ParsedHunkHeader<'_>, String> {
    let trimmed = line.trim_end_matches('\r');
    let rest = trimmed
        .strip_prefix("@@ ")
        .ok_or_else(|| format!("malformed hunk header '{trimmed}'"))?;
    let Some(close_idx) = rest.find(" @@") else {
        return Err(format!("malformed hunk header '{trimmed}'"));
    };
    let range_part = &rest[..close_idx];
    let tail = &rest[close_idx + 3..];
    let mut parts = range_part.split(' ');
    let old_tok = parts
        .next()
        .ok_or_else(|| format!("malformed hunk header '{trimmed}'"))?;
    let new_tok = parts
        .next()
        .ok_or_else(|| format!("malformed hunk header '{trimmed}'"))?;
    if parts.next().is_some() {
        return Err(format!("malformed hunk header '{trimmed}'"));
    }
    let (old_start, old_count) = parse_hunk_range(old_tok, '-')?;
    let (new_start, new_count) = parse_hunk_range(new_tok, '+')?;
    Ok(ParsedHunkHeader {
        old_start,
        old_count,
        new_start,
        new_count,
        tail,
    })
}

/// Split a line slice produced by `split_inclusive('\n')` into its content
/// (without line ending) and its exact line ending (`"\r\n"`, `"\n"`, or `""`).
fn split_line_eol(raw: &str) -> (&str, &str) {
    if let Some(body) = raw.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = raw.strip_suffix('\n') {
        (body, "\n")
    } else {
        (raw, "")
    }
}

/// Detect an RFC 3676 email signature footer (`-- \n<version>` or
/// `-- \r\n<version>`) terminating a `format-patch` hunk under `--recount`.
///
/// Only triggers when `tail[0]` is literally `"-- "` (plus EOL), followed by a
/// non-hunk signature line (not empty, not starting with `' '`, `'+'`, `'-'`,
/// `'\\'`, or `"@@"`), and no subsequent `@@` hunk appears later in the
/// section. A genuine deletion of a `"- "` line (which appears as `"-- "`
/// followed by EOF, another hunk line, or another `@@` header) returns `false`.
fn is_email_signature_boundary(tail: &[&str]) -> bool {
    let Some(&first) = tail.first() else {
        return false;
    };
    let (first_content, _) = split_line_eol(first);
    if first_content != "-- " {
        return false;
    }
    let rest = &tail[1..];
    let Some(&next) = rest.first() else {
        // `-- ` at EOF is a genuine deletion of the line `- `.
        return false;
    };
    let (next_content, _) = split_line_eol(next);
    if next_content.is_empty()
        || next_content.starts_with(' ')
        || next_content.starts_with('+')
        || next_content.starts_with('-')
        || next_content.starts_with('\\')
        || next_content.starts_with("@@")
    {
        return false;
    }
    !rest
        .iter()
        .any(|line| split_line_eol(line).0.starts_with("@@"))
}

/// Normalize CRLF (`\r\n` -> `\n`) strictly on section header lines BEFORE the
/// first `@@` hunk header so `diffy::Patch::from_str` accepts CRLF-formatted
/// `--- `/`+++ ` headers without rejecting `\r` inside filenames, while
/// preserving exact `\r\n` vs `\n` bytes on every hunk body line.
fn normalize_section_header_crlf_for_diffy(section: &str) -> Cow<'_, str> {
    let mut needs_rewrite = false;
    for raw_line in section.split_inclusive('\n') {
        if raw_line.starts_with("@@") {
            break;
        }
        if raw_line.ends_with("\r\n") {
            needs_rewrite = true;
            break;
        }
    }
    if !needs_rewrite {
        return Cow::Borrowed(section);
    }
    let mut out = String::with_capacity(section.len());
    let mut in_headers = true;
    for raw_line in section.split_inclusive('\n') {
        if in_headers && raw_line.starts_with("@@") {
            in_headers = false;
        }
        if in_headers && let Some(stripped) = raw_line.strip_suffix("\r\n") {
            out.push_str(stripped);
            out.push('\n');
        } else {
            out.push_str(raw_line);
        }
    }
    Cow::Owned(out)
}

/// Source filename and 1-based starting line of a patch section for Git-style
/// `corrupt patch at <file>:<line>` diagnostics (SAA-09).
#[derive(Clone, Copy, Debug)]
struct PatchSourceLoc<'a> {
    source: &'a str,
    start_line: usize,
}

impl<'a> PatchSourceLoc<'a> {
    fn line_at(&self, zero_based_idx: usize) -> usize {
        self.start_line + zero_based_idx
    }

    fn corrupt_patch(&self, zero_based_idx: usize) -> String {
        format!(
            "corrupt patch at {}:{}",
            self.source,
            self.line_at(zero_based_idx)
        )
    }

    fn corrupt_binary_patch(&self, zero_based_idx: usize, detail: &str) -> String {
        format!(
            "corrupt binary patch at {}:{}: {detail}",
            self.source,
            self.line_at(zero_based_idx)
        )
    }

    fn unrecognized_binary_patch(&self, zero_based_idx: usize) -> String {
        format!(
            "unrecognized binary patch at {}:{}",
            self.source,
            self.line_at(zero_based_idx)
        )
    }
}

fn format_corrupt_patch(loc: Option<PatchSourceLoc<'_>>, idx: usize, fallback: String) -> String {
    match loc {
        Some(loc) => loc.corrupt_patch(idx),
        None => fallback,
    }
}

/// Validate text hunk fragments and, when `recount` is enabled, rewrite each
/// `@@` header with the actual old/new line counts from its hunk body
/// (ADR-AP-03 / ADR-AP-04 / AP-12 / AP-06).
///
/// - Verified SVN empty-deletion sections (`@@ +1 0,0 @@`) and non-hunk
///   sections (binary, mode-only, rename/copy without hunks) pass through
///   untouched.
/// - Without `--recount`, any fragment with zero `+` and zero `-` lines
///   (pure-context no-op) is rejected as corrupt.
/// - With `--recount`, counts are recomputed from actual body lines while
///   preserving exact CRLF/LF line endings, matching context no-op fragments
///   are permitted, trailing RFC 3676 email signature footers (`-- \n<ver>`)
///   cleanly terminate the final hunk, and truncated/malformed hunks or
///   unexpected lines are rejected fail-closed while enforcing `MAX_PATCH_BYTES`.
fn preprocess_section_hunks(
    section: &str,
    strip: u32,
    recount: bool,
    budget: &mut PatchMemoryBudget,
    loc: Option<PatchSourceLoc<'_>>,
) -> Result<String, String> {
    // When running from `apply` (`loc.is_some()`), fully validate binary
    // payloads (base85 + bounded inflate + exact declared length) so even
    // report-only modes (`--stat`/`--numstat`/`--summary`) report corrupt
    // binary patches with exact `<file>:<line>` diagnostics (SAA-09 AC2).
    let headers = parse_section_headers_inner(section, strip, budget, loc.is_some(), loc)?;
    if !headers.has_hunks {
        return Ok(section.to_string());
    }

    let raw_lines: Vec<&str> = section.split_inclusive('\n').collect();
    let Some(first_hunk_idx) = raw_lines
        .iter()
        .position(|line| split_line_eol(line).0.starts_with("@@"))
    else {
        return Ok(section.to_string());
    };

    if !recount {
        let mut idx = first_hunk_idx;
        let mut last_hunk_end = first_hunk_idx;
        while idx < raw_lines.len() {
            let line = split_line_eol(raw_lines[idx]).0;
            if !line.starts_with("@@") {
                idx += 1;
                continue;
            }
            let hunk_hdr_idx = idx;
            let hdr = parse_hunk_header(line)
                .map_err(|detail| format_corrupt_patch(loc, hunk_hdr_idx, detail))?;
            let mut old_rem = hdr.old_count;
            let mut new_rem = hdr.new_count;
            let mut added = 0usize;
            let mut deleted = 0usize;
            idx += 1;
            while old_rem > 0 || new_rem > 0 {
                let Some(&raw_body_line) = raw_lines.get(idx) else {
                    return Err(format_corrupt_patch(
                        loc,
                        idx,
                        "corrupt patch: truncated hunk".to_string(),
                    ));
                };
                let body_line = split_line_eol(raw_body_line).0;
                if body_line.starts_with("@@ ") {
                    return Err(format_corrupt_patch(
                        loc,
                        idx,
                        "corrupt patch: truncated hunk".to_string(),
                    ));
                } else if body_line.starts_with(' ') || body_line.is_empty() {
                    if old_rem == 0 || new_rem == 0 {
                        return Err(format_corrupt_patch(
                            loc,
                            idx,
                            "corrupt patch: hunk line count mismatch".to_string(),
                        ));
                    }
                    old_rem -= 1;
                    new_rem -= 1;
                } else if body_line.starts_with('+') {
                    if new_rem == 0 {
                        return Err(format_corrupt_patch(
                            loc,
                            idx,
                            "corrupt patch: hunk line count mismatch".to_string(),
                        ));
                    }
                    new_rem -= 1;
                    added += 1;
                } else if body_line.starts_with('-') {
                    if old_rem == 0 {
                        return Err(format_corrupt_patch(
                            loc,
                            idx,
                            "corrupt patch: hunk line count mismatch".to_string(),
                        ));
                    }
                    old_rem -= 1;
                    deleted += 1;
                } else if body_line.starts_with('\\') {
                    // `\ No newline at end of file` does not consume line counts.
                } else {
                    return Err(format_corrupt_patch(
                        loc,
                        idx,
                        format!("corrupt patch: unexpected line in hunk: '{body_line}'"),
                    ));
                }
                idx += 1;
            }
            if raw_lines
                .get(idx)
                .is_some_and(|line| split_line_eol(line).0.starts_with('\\'))
            {
                idx += 1;
            }
            if added == 0 && deleted == 0 {
                return Err(format_corrupt_patch(
                    loc,
                    hunk_hdr_idx,
                    "corrupt patch: pure-context hunks require --recount".to_string(),
                ));
            }
            last_hunk_end = idx;
        }
        // Strip a trailing RFC 3676 email signature (`-- \n<version>` or
        // `-- \r\n<version>`) appended by `git format-patch` /
        // `libra format-patch` strictly after the final hunk's line counts are
        // exhausted, preserving exact line endings on all surviving lines so
        // `diffy::Patch::from_str` does not misread the signature as hunk body.
        if let Some(trailing) = raw_lines.get(last_hunk_end..)
            && trailing
                .iter()
                .map(|line| split_line_eol(line).0)
                .find(|line| !line.is_empty())
                .is_some_and(|line| line == "-- ")
        {
            return Ok(raw_lines[..last_hunk_end].concat());
        }
        return Ok(section.to_string());
    }

    let mut out = String::with_capacity(section.len());
    for header_line in &raw_lines[..first_hunk_idx] {
        out.push_str(header_line);
    }

    let mut idx = first_hunk_idx;
    while idx < raw_lines.len() {
        let hunk_hdr_idx = idx;
        let (hdr_content, hdr_eol) = split_line_eol(raw_lines[idx]);
        let hdr = parse_hunk_header(hdr_content)
            .map_err(|detail| format_corrupt_patch(loc, hunk_hdr_idx, detail))?;
        let hdr_eol = if hdr_eol.is_empty() { "\n" } else { hdr_eol };
        idx += 1;
        let mut actual_old = 0usize;
        let mut actual_new = 0usize;
        let mut saw_body_line = false;
        let mut hit_signature = false;
        let mut body: Vec<Cow<'_, str>> = Vec::new();
        while idx < raw_lines.len() {
            let raw_line = raw_lines[idx];
            let (body_content, body_eol) = split_line_eol(raw_line);
            if body_content.starts_with("@@") {
                break;
            }
            if is_email_signature_boundary(&raw_lines[idx..]) {
                hit_signature = true;
                break;
            }
            if body_content.starts_with(' ') {
                actual_old += 1;
                actual_new += 1;
                saw_body_line = true;
                body.push(Cow::Borrowed(raw_line));
            } else if body_content.is_empty() {
                actual_old += 1;
                actual_new += 1;
                saw_body_line = true;
                let eol = if body_eol.is_empty() { "\n" } else { body_eol };
                body.push(Cow::Owned(format!(" {eol}")));
            } else if body_content.starts_with('+') {
                actual_new += 1;
                saw_body_line = true;
                body.push(Cow::Borrowed(raw_line));
            } else if body_content.starts_with('-') {
                actual_old += 1;
                saw_body_line = true;
                body.push(Cow::Borrowed(raw_line));
            } else if body_content.starts_with('\\') {
                if !saw_body_line {
                    return Err(format_corrupt_patch(
                        loc,
                        idx,
                        "corrupt patch: unexpected '\\' without preceding hunk line".to_string(),
                    ));
                }
                body.push(Cow::Borrowed(raw_line));
            } else {
                return Err(format_corrupt_patch(
                    loc,
                    idx,
                    format!("corrupt patch: unexpected line in recounted hunk: '{body_content}'"),
                ));
            }
            idx += 1;
        }
        if actual_old == 0 && actual_new == 0 {
            return Err(format_corrupt_patch(
                loc,
                hunk_hdr_idx,
                "corrupt patch: truncated or empty hunk".to_string(),
            ));
        }
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@{}{}",
            hdr.old_start, actual_old, hdr.new_start, actual_new, hdr.tail, hdr_eol
        ));
        for body_line in body {
            out.push_str(&body_line);
        }
        if out.len() > MAX_PATCH_BYTES {
            return Err(format!(
                "patch exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ));
        }
        if hit_signature {
            break;
        }
    }
    Ok(out)
}

fn preprocess_patch_hunks(patch_text: &str, strip: u32, recount: bool) -> Result<String, String> {
    let mut out = String::with_capacity(patch_text.len());
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let processed = preprocess_section_hunks(&section, strip, recount, &mut budget, None)?;
        out.push_str(&processed);
        if out.len() > MAX_PATCH_BYTES {
            return Err(format!(
                "patch exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ));
        }
    }
    Ok(out)
}

/// Shared ADR-AP-03 preprocessing pipeline with per-source `<file>:<line>`
/// tracking for `libra apply` (SAA-09).
fn preprocess_named_patches_pipeline(
    inputs: &[NamedPatchInput],
    strip: u32,
    recount: bool,
    whitespace: WhitespaceMode,
) -> Result<String, String> {
    let mut out = String::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for input in inputs {
        if input.text.len() > MAX_PATCH_BYTES {
            return Err(format!(
                "patch exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ));
        }
        if input.text.trim().is_empty() {
            continue;
        }
        for (start_line, section) in split_file_patches_with_lines(&input.text) {
            let loc = PatchSourceLoc {
                source: &input.source,
                start_line,
            };
            let normalized = normalize_section_quoted_prefixes(&section)?;
            let processed = preprocess_section_hunks(
                normalized.as_ref(),
                strip,
                recount,
                &mut budget,
                Some(loc),
            )?;
            out.push_str(&processed);
            if out.len() > MAX_PATCH_BYTES {
                return Err(format!(
                    "patch exceeds the {} MiB limit",
                    MAX_PATCH_BYTES / (1024 * 1024)
                ));
            }
        }
    }
    if out.trim().is_empty() {
        return Ok(out);
    }
    match whitespace {
        WhitespaceMode::Fix | WhitespaceMode::Strip => fix_patch_whitespace(&out, strip),
        WhitespaceMode::Default
        | WhitespaceMode::Nowarn
        | WhitespaceMode::Warn
        | WhitespaceMode::Error
        | WhitespaceMode::ErrorAll => Ok(out),
    }
}

/// Shared ADR-AP-03 preprocessing pipeline (stages 1–4):
/// 1. traditional header recognition / safe quoted-prefix handling
/// 2. verified SVN empty-deletion metadata projection
/// 3. hunk validation and optional `--recount`
/// 4. optional `--whitespace=fix`/`strip` on added (`+`) hunk lines
///
/// Each optional step runs only when enabled, and `MAX_PATCH_BYTES` is enforced
/// at every stage so patch data can never be rewritten outside the memory cap.
pub(crate) fn preprocess_patch_pipeline(
    patch_text: &str,
    strip: u32,
    recount: bool,
    whitespace: WhitespaceMode,
) -> Result<String, String> {
    if patch_text.len() > MAX_PATCH_BYTES {
        return Err(format!(
            "patch exceeds the {} MiB limit",
            MAX_PATCH_BYTES / (1024 * 1024)
        ));
    }
    let normalized = normalize_patch_quoted_prefixes(patch_text)?;
    if normalized.trim().is_empty() {
        return Ok(normalized.into_owned());
    }
    let preprocessed = preprocess_patch_hunks(normalized.as_ref(), strip, recount)?;
    match whitespace {
        WhitespaceMode::Fix | WhitespaceMode::Strip => fix_patch_whitespace(&preprocessed, strip),
        WhitespaceMode::Default
        | WhitespaceMode::Nowarn
        | WhitespaceMode::Warn
        | WhitespaceMode::Error
        | WhitespaceMode::ErrorAll => Ok(preprocessed),
    }
}

struct WhitespaceIssue {
    source: String,
    patch_line: usize,
    reason: String,
    payload: String,
}

fn section_whitespace_rule(
    headers: &SectionHeaders,
    section: &str,
    strip: u32,
    directory: Option<&str>,
    base_rule: crate::command::diff::options::WhitespaceRule,
) -> Result<crate::command::diff::options::WhitespaceRule, String> {
    let target_path = headers
        .single_target(section, strip, directory)
        .ok()
        .or_else(|| headers.display_target(directory));
    let rule = match target_path.as_deref() {
        Some(path) => crate::command::diff::options::resolve_whitespace_rule_for_path(
            base_rule,
            Path::new(path),
        ),
        None => base_rule,
    };
    crate::command::diff::options::validate_whitespace_rule(rule).map_err(|err| err.to_string())?;
    Ok(rule)
}

/// Scan validated text hunks for default Git whitespace errors (`blank-at-eol`,
/// `space-before-tab`, and `blank-at-eof` on trailing added blank lines).
fn scan_patch_whitespace_issues(
    patch_text: &str,
    strip: u32,
) -> Result<Vec<WhitespaceIssue>, String> {
    scan_patch_whitespace_issues_with_rules(
        patch_text,
        strip,
        None,
        crate::command::diff::options::WhitespaceRule::default(),
        "patch",
    )
}

/// Scan validated text hunks honoring `core.whitespace` and `.gitattributes`
/// rules (`blank-at-eol`, `space-before-tab`, `indent-with-non-tab`,
/// `tab-in-indent`, `blank-at-eof`, `cr-at-eol`, `incomplete-line`, `tabwidth`).
fn scan_patch_whitespace_issues_with_rules(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
    base_rule: crate::command::diff::options::WhitespaceRule,
    source: &str,
) -> Result<Vec<WhitespaceIssue>, String> {
    let mut issues = Vec::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for (section_start_line, section) in split_file_patches_with_lines(patch_text) {
        let headers = parse_section_headers_metadata(&section, strip, &mut budget)?;
        if !headers.has_hunks {
            continue;
        }
        let rule = section_whitespace_rule(&headers, &section, strip, directory, base_rule)?;
        if rule.disabled {
            continue;
        }
        let raw_lines: Vec<&str> = section.split_inclusive('\n').collect();
        let Some(first_hunk_idx) = raw_lines
            .iter()
            .position(|line| split_line_eol(line).0.starts_with("@@"))
        else {
            continue;
        };
        let mut idx = first_hunk_idx;
        let mut last_hunk_trailing_blank_line: Option<usize> = None;
        while idx < raw_lines.len() {
            let raw_line = raw_lines[idx];
            let (line_body, _) = split_line_eol(raw_line);
            if !line_body.starts_with("@@") {
                idx += 1;
                continue;
            }
            let hdr = parse_hunk_header(line_body)?;
            idx += 1;
            let mut old_rem = hdr.old_count;
            let mut new_rem = hdr.new_count;
            let mut hunk_trailing_blank: Option<usize> = None;
            let mut saw_trailing_context = false;
            let mut last_added: Option<(usize, String, bool)> = None;
            while old_rem > 0 || new_rem > 0 {
                let Some(&body_raw) = raw_lines.get(idx) else {
                    return Err("corrupt patch: truncated hunk".to_string());
                };
                let patch_line = section_start_line + idx;
                let (body_content, body_eol) = split_line_eol(body_raw);
                if let Some(added_payload) = body_content.strip_prefix('+') {
                    if new_rem == 0 {
                        return Err("corrupt patch: hunk line count mismatch".to_string());
                    }
                    new_rem -= 1;
                    saw_trailing_context = false;
                    let has_cr = body_eol == "\r\n";
                    let check_slice = if has_cr {
                        Cow::Owned(format!("{added_payload}\r"))
                    } else {
                        Cow::Borrowed(added_payload)
                    };
                    let problems =
                        crate::command::diff::whitespace_problems(check_slice.as_ref(), rule);
                    if !problems.is_empty() {
                        issues.push(WhitespaceIssue {
                            source: source.to_string(),
                            patch_line,
                            reason: format!("{}.", problems.join(", ")),
                            payload: check_slice.into_owned(),
                        });
                        hunk_trailing_blank = None;
                        last_added = Some((patch_line, added_payload.to_string(), true));
                    } else if rule.blank_at_eof && added_payload.is_empty() {
                        if hunk_trailing_blank.is_none() {
                            hunk_trailing_blank = Some(patch_line);
                        }
                        last_added = Some((patch_line, added_payload.to_string(), false));
                    } else {
                        hunk_trailing_blank = None;
                        last_added = Some((patch_line, added_payload.to_string(), false));
                    }
                } else if body_content.starts_with('-') {
                    if old_rem == 0 {
                        return Err("corrupt patch: hunk line count mismatch".to_string());
                    }
                    old_rem -= 1;
                    saw_trailing_context = false;
                    hunk_trailing_blank = None;
                    last_added = None;
                } else if body_content.starts_with(' ') || body_content.is_empty() {
                    if old_rem == 0 || new_rem == 0 {
                        return Err("corrupt patch: hunk line count mismatch".to_string());
                    }
                    old_rem -= 1;
                    new_rem -= 1;
                    saw_trailing_context = true;
                    hunk_trailing_blank = None;
                    last_added = None;
                } else if body_content.starts_with('\\') {
                    // `\ No newline at end of file` on a deleted/context line
                    // (or mid-hunk) is never a whitespace error.
                    if let Some((added_line, added_text, already_flagged)) = last_added.take() {
                        if hunk_trailing_blank == Some(added_line) {
                            hunk_trailing_blank = None;
                        }
                        if rule.incomplete_line {
                            if already_flagged {
                                if let Some(last) = issues.last_mut()
                                    && last.patch_line == added_line
                                {
                                    let base = last.reason.trim_end_matches('.');
                                    last.reason = format!("{base}, no newline at the end of file.");
                                }
                            } else {
                                issues.push(WhitespaceIssue {
                                    source: source.to_string(),
                                    patch_line: added_line,
                                    reason: "no newline at the end of file.".to_string(),
                                    payload: added_text,
                                });
                            }
                        }
                    }
                } else {
                    return Err(format!(
                        "corrupt patch: unexpected line in hunk: '{body_content}'"
                    ));
                }
                idx += 1;
            }
            if let Some(&after_raw) = raw_lines.get(idx)
                && split_line_eol(after_raw).0.starts_with('\\')
            {
                idx += 1;
                if let Some((added_line, added_text, already_flagged)) = last_added.take() {
                    if hunk_trailing_blank == Some(added_line) {
                        hunk_trailing_blank = None;
                    }
                    if rule.incomplete_line {
                        if already_flagged {
                            if let Some(last) = issues.last_mut()
                                && last.patch_line == added_line
                            {
                                let base = last.reason.trim_end_matches('.');
                                last.reason = format!("{base}, no newline at the end of file.");
                            }
                        } else {
                            issues.push(WhitespaceIssue {
                                source: source.to_string(),
                                patch_line: added_line,
                                reason: "no newline at the end of file.".to_string(),
                                payload: added_text,
                            });
                        }
                    }
                }
            }
            last_hunk_trailing_blank_line = if saw_trailing_context {
                None
            } else {
                hunk_trailing_blank
            };
        }
        if rule.blank_at_eof
            && let Some(eof_line) = last_hunk_trailing_blank_line
        {
            issues.push(WhitespaceIssue {
                source: source.to_string(),
                patch_line: eof_line,
                reason: "new blank line at EOF.".to_string(),
                payload: String::new(),
            });
        }
    }
    Ok(issues)
}

fn format_whitespace_diagnostics(
    issues: &[WhitespaceIssue],
    max_items: Option<usize>,
    summary: String,
) -> Vec<String> {
    let mut lines = Vec::new();
    let limit = max_items.unwrap_or(issues.len()).min(issues.len());
    for issue in &issues[..limit] {
        lines.push(format!(
            "{}:{}: {}",
            issue.source, issue.patch_line, issue.reason
        ));
        if issue.reason == "new blank line at EOF." {
            lines.push("+".to_string());
        } else if !issue.payload.is_empty() {
            lines.push(format!("+{}", issue.payload));
        }
    }
    if issues.len() > limit {
        let squelched = issues.len() - limit;
        let noun = if squelched == 1 { "error" } else { "errors" };
        lines.push(format!("warning: squelched {squelched} whitespace {noun}"));
    }
    lines.push(summary);
    lines
}

/// Fix default Git whitespace errors (`blank-at-eol` and `space-before-tab` in
/// leading indentation) strictly on added (`+`) lines inside validated text
/// hunks, preserving line endings (`\r\n` vs `\n`), context lines, deleted
/// lines, headers, binary sections, and verified SVN empty deletions.
fn fix_patch_whitespace(patch_text: &str, strip: u32) -> Result<String, String> {
    fix_patch_whitespace_with_rules(
        patch_text,
        strip,
        None,
        crate::command::diff::options::WhitespaceRule::default(),
    )
}

fn fix_patch_whitespace_with_rules(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
    base_rule: crate::command::diff::options::WhitespaceRule,
) -> Result<String, String> {
    let mut out = String::with_capacity(patch_text.len());
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let fixed =
            fix_section_whitespace_with_rule(&section, strip, directory, base_rule, &mut budget)?;
        out.push_str(&fixed);
        if out.len() > MAX_PATCH_BYTES {
            return Err(format!(
                "patch exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ));
        }
    }
    Ok(out)
}

fn fix_section_whitespace_with_rule(
    section: &str,
    strip: u32,
    directory: Option<&str>,
    base_rule: crate::command::diff::options::WhitespaceRule,
    budget: &mut PatchMemoryBudget,
) -> Result<String, String> {
    let headers = parse_section_headers_metadata(section, strip, budget)?;
    if !headers.has_hunks {
        return Ok(section.to_string());
    }
    let rule = section_whitespace_rule(&headers, section, strip, directory, base_rule)?;
    if rule.disabled {
        return Ok(section.to_string());
    }
    let raw_lines: Vec<&str> = section.split_inclusive('\n').collect();
    let Some(first_hunk_idx) = raw_lines
        .iter()
        .position(|line| split_line_eol(line).0.starts_with("@@"))
    else {
        return Ok(section.to_string());
    };

    let mut out = String::with_capacity(section.len());
    for header_line in &raw_lines[..first_hunk_idx] {
        out.push_str(header_line);
    }

    let mut idx = first_hunk_idx;
    while idx < raw_lines.len() {
        let raw_line = raw_lines[idx];
        let (line_body, _) = split_line_eol(raw_line);
        if !line_body.starts_with("@@") {
            out.push_str(raw_line);
            idx += 1;
            continue;
        }
        let hdr = parse_hunk_header(line_body)?;
        out.push_str(raw_line);
        idx += 1;

        let mut old_rem = hdr.old_count;
        let mut new_rem = hdr.new_count;
        while old_rem > 0 || new_rem > 0 {
            let Some(&body_raw) = raw_lines.get(idx) else {
                return Err("corrupt patch: truncated hunk".to_string());
            };
            let (body_content, body_eol) = split_line_eol(body_raw);
            if let Some(added_payload) = body_content.strip_prefix('+') {
                if new_rem == 0 {
                    return Err("corrupt patch: hunk line count mismatch".to_string());
                }
                new_rem -= 1;
                let (fixed_payload, fixed_eol) =
                    fix_added_line_whitespace_with_rule(added_payload, body_eol, rule);
                out.push('+');
                out.push_str(&fixed_payload);
                out.push_str(fixed_eol);
            } else if body_content.starts_with('-') {
                if old_rem == 0 {
                    return Err("corrupt patch: hunk line count mismatch".to_string());
                }
                old_rem -= 1;
                out.push_str(body_raw);
            } else if body_content.starts_with(' ') || body_content.is_empty() {
                if old_rem == 0 || new_rem == 0 {
                    return Err("corrupt patch: hunk line count mismatch".to_string());
                }
                old_rem -= 1;
                new_rem -= 1;
                out.push_str(body_raw);
            } else if body_content.starts_with('\\') {
                out.push_str(body_raw);
            } else {
                return Err(format!(
                    "corrupt patch: unexpected line in hunk: '{body_content}'"
                ));
            }
            if out.len() > MAX_PATCH_BYTES {
                return Err(format!(
                    "patch exceeds the {} MiB limit",
                    MAX_PATCH_BYTES / (1024 * 1024)
                ));
            }
            idx += 1;
        }
    }
    Ok(out)
}

/// Apply Git's `--whitespace=fix` transformation to a single added line
/// payload according to `rule`.
fn fix_added_line_whitespace_with_rule<'a>(
    line: &'a str,
    eol: &'a str,
    rule: crate::command::diff::options::WhitespaceRule,
) -> (Cow<'a, str>, &'a str) {
    let tabwidth = rule.tabwidth.max(1);
    let fixed_eol = if rule.blank_at_eol && !rule.cr_at_eol && eol == "\r\n" {
        "\n"
    } else {
        eol
    };
    let trimmed = if rule.blank_at_eol {
        line.trim_end_matches([' ', '\t'])
    } else {
        line
    };
    let bytes = trimmed.as_bytes();
    let mut indent_end = 0usize;
    let mut has_space_before_tab = false;
    let mut has_tab = false;
    let mut saw_space = false;
    let mut consecutive_spaces = 0usize;
    let mut has_indent_with_spaces = false;
    while indent_end < bytes.len() {
        match bytes[indent_end] {
            b' ' => {
                saw_space = true;
                consecutive_spaces += 1;
                if consecutive_spaces >= tabwidth {
                    has_indent_with_spaces = true;
                }
                indent_end += 1;
            }
            b'\t' => {
                has_tab = true;
                if saw_space {
                    has_space_before_tab = true;
                }
                saw_space = false;
                consecutive_spaces = 0;
                indent_end += 1;
            }
            _ => break,
        }
    }

    if rule.tab_in_indent && has_tab {
        let mut fixed = String::with_capacity(trimmed.len() + tabwidth);
        let mut col = 0usize;
        for &b in &bytes[..indent_end] {
            match b {
                b' ' => {
                    fixed.push(' ');
                    col += 1;
                }
                b'\t' => {
                    let spaces = tabwidth - (col % tabwidth);
                    for _ in 0..spaces {
                        fixed.push(' ');
                    }
                    col += spaces;
                }
                _ => break,
            }
        }
        fixed.push_str(&trimmed[indent_end..]);
        return (Cow::Owned(fixed), fixed_eol);
    }

    if (rule.indent_with_non_tab && has_indent_with_spaces)
        || (rule.space_before_tab && has_space_before_tab)
    {
        let mut fixed = String::with_capacity(trimmed.len());
        let mut col = 0usize;
        let mut pending_spaces = 0usize;
        for &b in &bytes[..indent_end] {
            match b {
                b' ' => pending_spaces += 1,
                b'\t' => {
                    let total = col + pending_spaces;
                    let next_stop = (total / tabwidth + 1) * tabwidth;
                    let tabs = (next_stop - col) / tabwidth;
                    for _ in 0..tabs {
                        fixed.push('\t');
                    }
                    col = next_stop;
                    pending_spaces = 0;
                }
                _ => break,
            }
        }
        if rule.indent_with_non_tab {
            let tabs = pending_spaces / tabwidth;
            let rem_spaces = pending_spaces % tabwidth;
            for _ in 0..tabs {
                fixed.push('\t');
            }
            for _ in 0..rem_spaces {
                fixed.push(' ');
            }
        } else {
            for _ in 0..pending_spaces {
                fixed.push(' ');
            }
        }
        fixed.push_str(&trimmed[indent_end..]);
        return (Cow::Owned(fixed), fixed_eol);
    }

    (Cow::Borrowed(trimmed), fixed_eol)
}

/// Keep only sections matching `--include` (when any) and not matching
/// `--exclude`. Matching uses fnmatch-style globs against the `-p`-stripped
/// and `--directory`-projected target path.
#[derive(Clone, Copy)]
enum FilterAction {
    Include,
    Exclude,
}

/// Reconstruct `--include`/`--exclude` in command-line order. Clap stores the
/// two lists separately, but Git's rule is "the first matching pattern
/// decides", so the interleaved order matters (`--exclude=* --include=a.txt`
/// skips while `--include=a.txt --exclude=*` applies).
fn ordered_filter_rules() -> Vec<(FilterAction, String)> {
    let mut rules = Vec::new();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        if let Some(value) = arg.strip_prefix("--include=") {
            rules.push((FilterAction::Include, value.to_string()));
        } else if arg == "--include"
            && let Some(value) = argv.get(index + 1)
        {
            rules.push((FilterAction::Include, value.clone()));
            index += 1;
        } else if let Some(value) = arg.strip_prefix("--exclude=") {
            rules.push((FilterAction::Exclude, value.to_string()));
        } else if arg == "--exclude"
            && let Some(value) = argv.get(index + 1)
        {
            rules.push((FilterAction::Exclude, value.clone()));
            index += 1;
        }
        index += 1;
    }
    rules
}

fn filter_patch_sections(
    patch_text: &str,
    rules: &[(FilterAction, String)],
    strip: u32,
    directory: Option<&str>,
) -> Result<String, String> {
    if rules.is_empty() {
        return Ok(patch_text.to_string());
    }
    let compiled: Vec<(FilterAction, ignore::gitignore::Gitignore)> = rules
        .iter()
        .filter_map(|(action, pattern)| {
            let mut builder = ignore::gitignore::GitignoreBuilder::new("");
            builder.add_line(None, pattern).ok()?;
            builder.build().ok().map(|gi| (*action, gi))
        })
        .collect();
    let mut out = String::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let headers = parse_section_headers_metadata(&section, strip, &mut budget)?;
        let target = headers
            .single_target(&section, strip, directory)
            .unwrap_or_else(|_| headers.display_target(directory).unwrap_or_default());
        let mut keep = true;
        for (action, matcher) in &compiled {
            let matched = matcher.matched_path_or_any_parents(Path::new(&target), false);
            if matched.is_ignore() || matched.is_whitelist() {
                keep = matches!(action, FilterAction::Include);
                break;
            }
        }
        if keep {
            out.push_str(&section);
        }
    }
    Ok(out)
}

/// Render a `--stat` summary for a patch without applying, matching Git's
/// padded name/count columns and its omission of zero insertion/deletion
/// clauses in the trailing summary line.
fn format_apply_stat(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
) -> Result<String, String> {
    struct Entry {
        target: String,
        insertions: usize,
        deletions: usize,
        binary: bool,
    }
    let mut entries = Vec::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let headers = parse_section_headers_metadata(&section, strip, &mut budget)?;
        let target = headers
            .single_target(&section, strip, directory)
            .unwrap_or_else(|_| headers.display_target(directory).unwrap_or_default());
        let (insertions, deletions) = count_section_changes(&section);
        entries.push(Entry {
            target,
            insertions,
            deletions,
            binary: headers.has_binary || headers.binary.is_some() || headers.binary_marker,
        });
    }
    if entries.is_empty() {
        return Ok(String::new());
    }
    let name_width = entries
        .iter()
        .map(|entry| entry.target.chars().count())
        .max()
        .unwrap_or(0);
    let count_width = entries
        .iter()
        .map(|entry| (entry.insertions + entry.deletions).to_string().len())
        .max()
        .unwrap_or(0)
        .max(4);
    let mut out = String::new();
    let mut files = 0usize;
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for entry in &entries {
        files += 1;
        if entry.binary {
            out.push_str(&format!(
                " {:<name_width$} | {:>count_width$}\n",
                entry.target,
                "Bin",
                name_width = name_width,
                count_width = count_width
            ));
            continue;
        }
        insertions += entry.insertions;
        deletions += entry.deletions;
        let total = entry.insertions + entry.deletions;
        out.push_str(&format!(
            " {:<name_width$} | {:>count_width$} {}\n",
            entry.target,
            total,
            "+".repeat(entry.insertions) + &"-".repeat(entry.deletions),
            name_width = name_width,
            count_width = count_width,
        ));
    }
    let mut clauses = vec![format!(
        "{files} file{} changed",
        if files == 1 { "" } else { "s" }
    )];
    if insertions > 0 {
        clauses.push(format!(
            "{insertions} insertion{}(+)",
            if insertions == 1 { "" } else { "s" }
        ));
    }
    if deletions > 0 {
        clauses.push(format!(
            "{deletions} deletion{}(-)",
            if deletions == 1 { "" } else { "s" }
        ));
    }
    out.push_str(&format!(" {}\n", clauses.join(", ")));
    Ok(out)
}

/// Render `--numstat`: `insertions\tdeletions\tpath`, with `-\t-` for binary
/// sections and the post-image path for renames.
fn format_apply_numstat(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
) -> Result<String, String> {
    let mut out = String::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let headers = parse_section_headers_metadata(&section, strip, &mut budget)?;
        let target = headers
            .single_target(&section, strip, directory)
            .unwrap_or_else(|_| headers.display_target(directory).unwrap_or_default());
        let binary = headers.has_binary || headers.binary.is_some() || headers.binary_marker;
        let (ins, del) = count_section_changes(&section);
        if binary {
            out.push_str(&format!("-\t-\t{target}\n"));
        } else {
            out.push_str(&format!("{ins}\t{del}\t{target}\n"));
        }
    }
    Ok(out)
}

/// Format a rename/copy path pair matching `git apply --summary`
/// (`show_rename_copy` in Git `apply.c`): fold the longest shared directory
/// prefix into `<prefix>{<old_rest> => <new_rest>}`, or emit `<old> => <new>`
/// when no common directory prefix exists.
fn format_rename_copy_path(old: &str, new: &str) -> String {
    let mut prefix_end = 0usize;
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let min_len = old_bytes.len().min(new_bytes.len());
    for i in 0..min_len {
        if old_bytes[i] != new_bytes[i] {
            break;
        }
        if old_bytes[i] == b'/' {
            prefix_end = i + 1;
        }
    }
    if prefix_end > 0 {
        format!(
            "{}{{{} => {}}}",
            &old[..prefix_end],
            &old[prefix_end..],
            &new[prefix_end..]
        )
    } else {
        format!("{old} => {new}")
    }
}

/// Render `--summary`: created, deleted, renamed, copied, and mode-changed files.
fn format_apply_summary(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
) -> Result<String, String> {
    let mut out = String::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let headers = parse_section_headers_metadata(&section, strip, &mut budget)?;
        let target = headers
            .single_target(&section, strip, directory)
            .unwrap_or_else(|_| headers.display_target(directory).unwrap_or_default());
        if let (Some(from), Some(to)) = headers.rename_pair(directory) {
            let pct = headers.similarity_index.unwrap_or(100);
            out.push_str(&format!(
                " rename {} ({pct}%)\n",
                format_rename_copy_path(&from, &to)
            ));
            if let (Some(old), Some(new)) = (headers.old_mode, headers.new_mode)
                && old != new
            {
                out.push_str(&format!(" mode change {old:06o} => {new:06o} {to}\n"));
            }
        } else if let (Some(from), Some(to)) = headers.copy_pair(directory) {
            let pct = headers.similarity_index.unwrap_or(100);
            out.push_str(&format!(
                " copy {} ({pct}%)\n",
                format_rename_copy_path(&from, &to)
            ));
            if let (Some(old), Some(new)) = (headers.old_mode, headers.new_mode)
                && old != new
            {
                out.push_str(&format!(" mode change {old:06o} => {new:06o} {to}\n"));
            }
        } else if let Some(mode) = headers.new_file_mode {
            out.push_str(&format!(" create mode {mode:06o} {target}\n"));
        } else if let Some(mode) = headers.deleted_file_mode {
            out.push_str(&format!(" delete mode {mode:06o} {target}\n"));
        } else if let (Some(old), Some(new)) = (headers.old_mode, headers.new_mode)
            && old != new
        {
            out.push_str(&format!(" mode change {old:06o} => {new:06o} {target}\n"));
        }
    }
    Ok(out)
}

/// Count `+`/`-` body lines in a section (excluding headers).
fn count_section_changes(section: &str) -> (usize, usize) {
    let mut ins = 0usize;
    let mut del = 0usize;
    let mut in_hunks = false;
    for line in section.lines() {
        if line.starts_with("@@ ") {
            in_hunks = true;
            continue;
        }
        if !in_hunks {
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            ins += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            del += 1;
        }
    }
    (ins, del)
}

/// Reverse a patch: swap old/new sides, hunks, modes, rename/copy pairs and
/// binary literal/delta anchors. Binary sections re-anchor their literal to
/// the pre-image blob when it is locally resolvable, enforcing a shared
/// cumulative memory and output-size budget across all sections.
fn reverse_patch_text(patch_text: &str, strip: u32) -> Result<String, String> {
    reverse_patch_text_with_budget(
        patch_text,
        strip,
        MAX_PATCH_BYTES,
        resolve_local_base_blob_bounded,
    )
}

fn reverse_patch_text_with_budget<F>(
    patch_text: &str,
    _strip: u32,
    max_bytes: usize,
    mut resolve_blob: F,
) -> Result<String, String>
where
    F: FnMut(&str, usize) -> Result<Option<Vec<u8>>, String>,
{
    let mut out = String::new();
    let mut budget = PatchMemoryBudget::new(max_bytes);
    for section in split_file_patches(patch_text) {
        let mut lines: Vec<String> = Vec::new();
        let mut in_hunks = false;
        let mut binary = false;
        let mut index_old: Option<String> = None;
        let mut pending_minus: Option<String> = None;
        for line in section.lines() {
            if line == "GIT binary patch" {
                binary = true;
                lines.push(line.to_string());
                continue;
            }
            if line.starts_with("@@ ") {
                in_hunks = true;
                lines.push(reverse_hunk_header(line));
                continue;
            }
            if let Some(rest) = line.strip_prefix("diff --git ")
                && let Some((left, right)) = rest.split_once(" b/")
            {
                let left_name = left.strip_prefix("a/").unwrap_or(left);
                lines.push(format!("diff --git a/{right} b/{left_name}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                // Buffer the minus side; the immediately following `+++` line
                // supplies the swapped value so `---` still precedes `+++`.
                pending_minus = Some(rest.to_string());
                continue;
            }
            if let Some(rest) = line.strip_prefix("+++ ") {
                let minus = pending_minus
                    .take()
                    .unwrap_or_else(|| "/dev/null".to_string());
                lines.push(format!("--- {rest}"));
                lines.push(format!("+++ {minus}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("old mode ") {
                lines.push(format!("new mode {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("new mode ") {
                lines.push(format!("old mode {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("new file mode ") {
                lines.push(format!("deleted file mode {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("deleted file mode ") {
                lines.push(format!("new file mode {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("rename from ") {
                lines.push(format!("rename from {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("rename to ") {
                lines.push(format!("rename to {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("copy from ") {
                lines.push(format!("copy from {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("copy to ") {
                lines.push(format!("copy to {rest}"));
                continue;
            }
            if let Some(rest) = line.strip_prefix("index ")
                && let Some((old, new)) = rest.split_once("..")
            {
                index_old = Some(old.to_string());
                lines.push(format!("index {new}..{old}"));
                continue;
            }
            if in_hunks && !binary {
                if let Some(rest) = line.strip_prefix('+') {
                    lines.push(format!("-{rest}"));
                    continue;
                }
                if let Some(rest) = line.strip_prefix('-') {
                    lines.push(format!("+{rest}"));
                    continue;
                }
            }
            if binary && (line.starts_with("literal ") || line.starts_with("delta ")) {
                let (kind, size) = line.split_once(' ').unwrap_or((line, "0"));
                let kind = if kind == "literal" {
                    "delta"
                } else {
                    "literal"
                };
                lines.push(format!("{kind} {size}"));
                continue;
            }
            lines.push(line.to_string());
        }

        // Binary reverse: replace the whole binary payload with a literal of
        // the pre-image blob when it can be resolved locally, bounded by the
        // shared cumulative budget.
        if binary
            && let Some(old_oid) = index_old.clone()
            && let Some(pre_image) = resolve_blob(&old_oid, budget.remaining_decoded())?
        {
            budget.charge_decoded(pre_image.len() as u64, "reversed binary patch preimage")?;
            let deflated = crate::command::diff::zlib_deflate(&pre_image);
            let encoded = crate::command::diff::git_base85(&deflated);
            let mut rebuilt: Vec<String> = Vec::new();
            let mut saw_marker = false;
            for line in lines {
                if line.starts_with("literal ") || line.starts_with("delta ") {
                    if saw_marker {
                        continue;
                    }
                    saw_marker = true;
                    rebuilt.push(format!("literal {}", pre_image.len()));
                    for encoded_line in encoded.lines() {
                        rebuilt.push(encoded_line.to_string());
                    }
                } else {
                    rebuilt.push(line);
                }
            }
            lines = rebuilt;
        }

        let section_out = format!("{}\n", lines.join("\n"));
        let next_len = out
            .len()
            .checked_add(section_out.len())
            .ok_or_else(|| budget.limit_error("reversed patch"))?;
        if next_len > max_bytes {
            return Err(budget.limit_error("reversed patch"));
        }
        budget.update_retained(out.len(), next_len)?;
        out.push_str(&section_out);
    }
    Ok(out)
}

/// Swap the ranges in a `@@ -a,b +c,d @@` header, preserving any trailing
/// function context.
fn reverse_hunk_header(line: &str) -> String {
    let Some(start) = line.find("@@ ") else {
        return line.to_string();
    };
    let rest = &line[start + 3..];
    let Some(end) = rest.find(" @@") else {
        return line.to_string();
    };
    let ranges = &rest[..end];
    let tail = &rest[end + 3..];
    let Some((left, right)) = ranges.split_once(" +") else {
        return line.to_string();
    };
    let left = left.strip_prefix('-').unwrap_or(left);
    format!("@@ -{right} +{left} @@{tail}")
}

/// Stream-hash a regular file opened beneath `root` as a Git blob in O(1)
/// memory (64 KiB buffer) without loading the file into RAM.
///
/// Fails closed if the file grows or shrinks concurrently while being hashed.
fn stream_hash_regular_file_beneath(
    root: &fs::File,
    rel: &Path,
) -> io::Result<(u32, git_internal::hash::ObjectHash)> {
    let mut file = beneath::open_file_beneath_blocking(root, rel)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let expected_len = meta.len();
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::MetadataExt;
        meta.mode()
    };
    #[cfg(not(unix))]
    let mode = 0o100644;

    let mut hasher =
        git_internal::utils::HashAlgorithm::new_for_kind(git_internal::hash::get_hash_kind());
    hasher.update(format!("blob {expected_len}\0").as_bytes());
    let mut buf = [0u8; 64 * 1024];
    let mut total_read = 0u64;
    loop {
        let n = io::Read::read(&mut file, &mut buf)?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > expected_len {
            return Err(io::Error::other(format!(
                "file '{}' changed size while hashing",
                rel.display()
            )));
        }
        hasher.update(&buf[..n]);
    }
    if total_read != expected_len {
        return Err(io::Error::other(format!(
            "file '{}' changed size while hashing",
            rel.display()
        )));
    }
    Ok((mode, hasher.finalize_object_hash()))
}

/// Stage patched targets after a successful apply.
/// `apply --index` precondition: every touched path's working-tree content,
/// file type, and (when `filemode` is enabled) executable bit must equal the
/// stage-0 index entry (Git's `<path>: does not match index`).
fn ensure_paths_match_index(targets: &[String], filemode: bool) -> Result<(), String> {
    use git_internal::internal::index::Index;

    let index_path = crate::utils::path::index();
    let index =
        Index::load(&index_path).map_err(|error| format!("failed to load the index: {error}"))?;
    let workdir = util::working_dir();
    let root = beneath::open_root(&workdir)
        .map_err(|error| format!("failed to open working tree root: {error}"))?;
    let target_set: HashSet<&str> = targets.iter().map(String::as_str).collect();
    for target in targets {
        let index_entry = index.get(target, 0);
        let rel = Path::new(target);
        let mode_and_hash = match beneath::lstat_beneath(&root, rel) {
            Ok(stat) if stat.is_symlink => {
                return Err(format!(
                    "refusing symlink patch path '{target}': '{target}' is a symlink"
                ));
            }
            Ok(stat) if !stat.is_file => {
                return Err(format!(
                    "failed to read '{target}': path is not a regular file"
                ));
            }
            Ok(_) => {
                let (mode, hash) = stream_hash_regular_file_beneath(&root, rel)
                    .map_err(|error| format!("failed to read '{target}': {error}"))?;
                Some((mode, hash))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                // Allow a file-to-directory patch where a regular file ancestor
                // is itself in `targets` (scheduled for deletion), while still
                // rejecting any symlink ancestor.
                let mut found_file_ancestor = false;
                for ancestor in strict_ancestors(target) {
                    match beneath::lstat_beneath(&root, Path::new(ancestor)) {
                        Ok(stat) if stat.is_symlink => {
                            return Err(format!(
                                "refusing symlink patch path '{target}': '{ancestor}' is a symlink"
                            ));
                        }
                        Ok(stat) if stat.is_file => {
                            if target_set.contains(ancestor) {
                                found_file_ancestor = true;
                            }
                            break;
                        }
                        Ok(stat) if stat.is_dir => continue,
                        Ok(_) => break,
                        Err(_) => break,
                    }
                }
                if found_file_ancestor {
                    None
                } else {
                    return Err(format!("failed to read '{target}': {error}"));
                }
            }
            Err(error) => return Err(format!("failed to read '{target}': {error}")),
        };
        match (index_entry, mode_and_hash) {
            (Some(entry), Some((mode, wt_hash))) => {
                let index_type = entry.mode & 0o170000;
                if index_type != 0o100000 {
                    return Err(format!("{target}: does not match index"));
                }
                if filemode {
                    let wt_exec = mode & 0o111 != 0;
                    let idx_exec = entry.mode & 0o111 != 0;
                    if wt_exec != idx_exec {
                        return Err(format!("{target}: does not match index"));
                    }
                }
                if wt_hash != entry.hash {
                    return Err(format!("{target}: does not match index"));
                }
            }
            (Some(_), None) => return Err(format!("{target}: does not match index")),
            (None, Some(_)) => {
                return Err(format!("{target}: already exists in working directory"));
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// Yield every strict slash-separated ancestor path of `path`
/// (e.g. `"a/b/c"` yields `"a"` and `"a/b"`).
fn strict_ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(idx, _)| &path[..idx])
}

/// Pre-check prepared index mutations against existing index entries so
/// `--cached` cannot introduce symlink ancestor escapes or file/directory
/// collisions in the index.
fn validate_prepared_against_index(
    index: &git_internal::internal::index::Index,
    entries: &[StagedPatchEntry],
) -> Result<(), String> {
    let deleted: HashSet<&str> = entries
        .iter()
        .filter(|(_, content, _)| content.is_none())
        .map(|(target, _, _)| target.as_str())
        .collect();
    let surviving: HashSet<&str> = entries
        .iter()
        .filter(|(_, content, _)| content.is_some())
        .map(|(target, _, _)| target.as_str())
        .collect();

    let mut existing_paths: HashMap<String, u32> = HashMap::new();
    for entry in index.tracked_entries(0) {
        if !deleted.contains(entry.name.as_str()) {
            existing_paths.insert(entry.name.clone(), entry.mode);
        }
    }

    for (target, content, _) in entries {
        for ancestor in strict_ancestors(target) {
            if let Some(&mode) = existing_paths.get(ancestor) {
                if mode & 0o170000 == 0o120000 {
                    return Err(format!(
                        "refusing symlink patch path '{target}': '{ancestor}' is a symlink in the index"
                    ));
                }
                return Err(format!(
                    "refusing conflicting patch path '{target}': '{ancestor}' is a file in the index"
                ));
            }
        }
        if content.is_some() {
            // Also check if `target` itself is an ancestor of an existing non-deleted index entry.
            for existing_path in existing_paths.keys() {
                if strict_ancestors(existing_path).any(|anc| anc == target) {
                    return Err(format!(
                        "refusing conflicting patch path '{target}': '{existing_path}' already exists beneath it in the index"
                    ));
                }
            }
        }
    }

    // Also guard against surviving targets colliding with any surviving descendant.
    for target in &surviving {
        for ancestor in strict_ancestors(target) {
            if surviving.contains(ancestor) {
                return Err(format!(
                    "refusing conflicting patch paths '{ancestor}' and '{target}'"
                ));
            }
        }
    }
    Ok(())
}

/// Stage prepared patch results directly into the index (`--cached`), without
/// touching the working tree, under a single `IndexTxLock` so concurrent index
/// updates are serialized cleanly.
fn stage_prepared_index(prepared: &PreparedPatch) -> CliResult<()> {
    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::blob::Blob,
    };

    use crate::utils::object_ext::BlobExt;

    let index_path = crate::utils::path::index();
    let lock = crate::utils::index_tx::acquire_lock(&index_path)
        .map_err(|error| CliError::fatal(format!("failed to lock the index: {error}")))?;
    let mut index = Index::load(&index_path)
        .map_err(|error| CliError::fatal(format!("failed to load the index: {error}")))?;
    let staged = prepared.staged_entries();
    validate_prepared_against_index(&index, &staged).map_err(|message| {
        CliError::fatal(message)
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let storage = util::objects_storage()
        .map_err(|error| CliError::fatal(format!("failed to open the object store: {error}")))?;
    // Remove deleted entries before inserting surviving entries so file/dir
    // replacements (`delete a`, `add a/b`) update the index cleanly.
    let (deletions, additions): (Vec<_>, Vec<_>) = staged
        .into_iter()
        .partition(|(_, content, _)| content.is_none());
    for (target, _, _) in deletions {
        index.remove(&target, 0);
    }
    for (target, content, mode) in additions {
        let Some(bytes) = content else {
            continue;
        };
        let existing_mode = index.get(&target, 0).map(|existing| existing.mode);
        let blob = Blob::from_content_bytes(bytes);
        blob.try_save().map_err(|error| {
            CliError::fatal(format!("failed to store blob for '{target}': {error}"))
        })?;
        let mut entry = IndexEntry::new_from_blob(target.clone(), blob.id, blob.data.len() as u32);
        if let Some(mode) = mode {
            entry.mode = mode;
        } else if let Some(existing_mode) = existing_mode {
            entry.mode = existing_mode;
        }
        crate::utils::index_ext::update_preserving_flags(&mut index, entry);
    }
    storage
        .flush_object_index_batch()
        .map_err(|error| CliError::fatal(format!("failed to flush stored objects: {error}")))?;
    crate::utils::index_tx::publish_with_resolve_undo_locked(&lock, &index, &index_path, &[])
        .map_err(|error| CliError::fatal(format!("failed to save the index: {error}")))?;
    Ok(())
}

enum StageAppliedIndexError {
    /// Failed before replacing `.libra/index`; the on-disk index is unchanged.
    BeforeIndexReplace(CliError),
    /// `.libra/index` was already atomically replaced with the applied patch
    /// and only a post-replace sidecar step failed.
    AfterIndexReplace(CliError),
}

/// Atomically stage all deletions, surviving files/symlinks/modes, and `--3way`
/// conflict stages from an applied patch under one `IndexTxLock`.
///
/// Every object write and index mutation happens in memory before a single
/// locked publish, and the error distinguishes pre-replace failures (index
/// untouched) from post-replace sidecar failures (index already committed).
fn stage_applied_worktree_index_atomic(
    staged: &[StagedPatchEntry],
    conflict_sides: &HashMap<String, ConflictSides>,
) -> Result<(), StageAppliedIndexError> {
    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::blob::Blob,
    };

    use crate::utils::{index_tx::LockedPublishError, object_ext::BlobExt};

    let pre_err = |err: CliError| StageAppliedIndexError::BeforeIndexReplace(err);

    let index_path = crate::utils::path::index();
    let lock = crate::utils::index_tx::acquire_lock(&index_path).map_err(|error| {
        pre_err(CliError::fatal(format!(
            "failed to lock the index: {error}"
        )))
    })?;
    let mut index = if index_path.exists() {
        Index::load(&index_path).map_err(|error| {
            pre_err(CliError::fatal(format!(
                "failed to load the index: {error}"
            )))
        })?
    } else {
        Index::new()
    };
    let workdir = util::working_dir();
    let storage = util::objects_storage().map_err(|error| {
        pre_err(CliError::fatal(format!(
            "failed to open the object store: {error}"
        )))
    })?;

    // 1. Remove deleted entries first so file-to-directory (`delete a`,
    //    `add a/b`) replacements do not collide with stale stage-0 entries.
    for (target, content, _) in staged {
        if content.is_none() {
            index.remove(target, 0);
        }
    }

    // 2. Stage surviving non-conflicted files and symlinks.
    for (target, content, mode) in staged {
        let Some(bytes) = content else {
            continue;
        };
        if conflict_sides.contains_key(target) {
            continue;
        }
        let existing_mode = index.get(target, 0).map(|existing| existing.mode);
        let blob = Blob::from_content_bytes(bytes.clone());
        blob.try_save().map_err(|error| {
            pre_err(CliError::fatal(format!(
                "failed to store blob for '{target}': {error}"
            )))
        })?;
        let is_symlink = mode.is_some_and(|m| m & 0o170000 == 0o120000);
        let mut entry = if is_symlink {
            let mut sym =
                IndexEntry::new_from_blob(target.clone(), blob.id, blob.data.len() as u32);
            sym.mode = 0o120000;
            crate::utils::index_path::canonicalize_entry(&mut sym);
            sym
        } else {
            let mut reg =
                crate::command::verified_index_entry(Path::new(target), blob.id, &workdir, None)
                    .map_err(|error| {
                        pre_err(CliError::fatal(format!(
                            "failed to refresh index entry for '{target}': {error}"
                        )))
                    })?;
            if let Some(m) = *mode {
                if reg.mode & 0o170000 == 0o100000 {
                    reg.mode = if m & 0o111 != 0 { 0o100755 } else { 0o100644 };
                }
            } else if let Some(prev) = existing_mode
                && prev & 0o170000 == 0o100000
            {
                reg.mode = prev;
            }
            reg
        };
        if let Some(m) = *mode
            && m & 0o170000 == 0o120000
        {
            entry.mode = 0o120000;
        }
        crate::utils::index_ext::update_preserving_flags(&mut index, entry);
    }

    // 3. Stage unmerged base/ours/theirs entries (stages 1/2/3) for any
    //    `--3way` conflicts, preserving each side's file mode.
    for (target, side) in conflict_sides {
        let ours_mode = index
            .remove(target, 0)
            .filter(|existing| existing.mode & 0o170000 == 0o100000)
            .map_or(0o100644, |existing| existing.mode);
        let base_mode = side.base_mode.unwrap_or(ours_mode);
        let theirs_mode = side.theirs_mode.unwrap_or(base_mode);
        for (stage, bytes, stage_mode) in [
            (1u8, &side.base, base_mode),
            (2u8, &side.ours, ours_mode),
            (3u8, &side.theirs, theirs_mode),
        ] {
            let blob = Blob::from_content_bytes(bytes.clone());
            blob.try_save().map_err(|error| {
                pre_err(CliError::fatal(format!(
                    "failed to store conflict blob for '{target}': {error}"
                )))
            })?;
            let mut entry =
                IndexEntry::new_from_blob(target.clone(), blob.id, blob.data.len() as u32);
            entry.mode = stage_mode;
            entry.flags.stage = stage;
            index.add(entry);
        }
    }

    storage.flush_object_index_batch().map_err(|error| {
        pre_err(CliError::fatal(format!(
            "failed to flush stored objects: {error}"
        )))
    })?;
    crate::utils::index_tx::publish_with_resolve_undo_locked_detailed(
        &lock,
        &index,
        &index_path,
        &[],
    )
    .map_err(|error| match error {
        LockedPublishError::BeforeReplace(err) => StageAppliedIndexError::BeforeIndexReplace(
            CliError::fatal(format!("failed to save the index: {err}")),
        ),
        LockedPublishError::AfterReplace(err) => StageAppliedIndexError::AfterIndexReplace(
            CliError::fatal(format!("failed to finalize index epoch state: {err}")),
        ),
    })?;
    Ok(())
}

/// Remove deleted targets from stage 0 of the index before staging surviving
/// targets (ensuring file-to-directory replacements like `delete a`, `add a/b`
/// do not collide with the stale index entry for `a`).
pub(crate) fn stage_apply_deletions(targets: &[String]) -> CliResult<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let index_path = crate::utils::path::index();
    let mut index = git_internal::internal::index::Index::load(&index_path)
        .map_err(|error| CliError::fatal(format!("failed to load the index: {error}")))?;
    let mut changed = false;
    for target in targets {
        if index.remove(target, 0).is_some() {
            changed = true;
        }
    }
    if changed {
        crate::utils::index_tx::publish(&index, &index_path)
            .map_err(|error| CliError::fatal(format!("failed to save the index: {error}")))?;
    }
    Ok(())
}

/// Write base/ours/theirs conflict stages (1/2/3) for `--3way` conflicts.
pub(crate) fn stage_conflict_sides(sides: &HashMap<String, ConflictSides>) -> CliResult<()> {
    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::blob::Blob,
    };

    use crate::utils::object_ext::BlobExt;

    if sides.is_empty() {
        return Ok(());
    }
    let index_path = crate::utils::path::index();
    let mut index = Index::load(&index_path)
        .map_err(|error| CliError::fatal(format!("failed to load the index: {error}")))?;
    let storage = util::objects_storage()
        .map_err(|error| CliError::fatal(format!("failed to open the object store: {error}")))?;
    for (target, side) in sides {
        // Remove any stage-0 entry so the path is purely unmerged (stages 1/2/3 only),
        // preserving each side's file mode (ours from the tracked index entry,
        // base/theirs from patch mode headers when present).
        let ours_mode = index
            .remove(target, 0)
            .filter(|existing| existing.mode & 0o170000 == 0o100000)
            .map_or(0o100644, |existing| existing.mode);
        let base_mode = side.base_mode.unwrap_or(ours_mode);
        let theirs_mode = side.theirs_mode.unwrap_or(base_mode);
        for (stage, bytes, stage_mode) in [
            (1u8, &side.base, base_mode),
            (2u8, &side.ours, ours_mode),
            (3u8, &side.theirs, theirs_mode),
        ] {
            let blob = Blob::from_content_bytes(bytes.clone());
            blob.try_save().map_err(|error| {
                CliError::fatal(format!(
                    "failed to store conflict blob for '{target}': {error}"
                ))
            })?;
            let mut entry =
                IndexEntry::new_from_blob(target.clone(), blob.id, blob.data.len() as u32);
            entry.mode = stage_mode;
            entry.flags.stage = stage;
            index.add(entry);
        }
    }
    storage
        .flush_object_index_batch()
        .map_err(|error| CliError::fatal(format!("failed to flush stored objects: {error}")))?;
    crate::utils::index_tx::publish(&index, &index_path)
        .map_err(|error| CliError::fatal(format!("failed to save the index: {error}")))?;
    Ok(())
}

/// One file section's in-memory state while preparing a multi-section patch.
#[derive(Debug)]
struct SectionEntry {
    /// `None` = removed by an earlier section.
    content: Option<Vec<u8>>,
    permissions: Option<fs::Permissions>,
    mode: Option<u32>,
    /// Pure mode-only change on an existing regular file with no content edit.
    mode_only: bool,
    /// Whether this entry carries decoded `GIT binary patch` payload bytes.
    is_binary: bool,
}

/// Reject any multi-section path collision before any worktree or index write:
///
/// 1. If ANY section creates, modifies, copies, renames, or leaves a symlink
///    at path `S` AND ANY other section (before or after) targets
///    `S/<descendant>`, reject fail-closed.
/// 2. If ANY surviving file or symlink target `P` collides with another
///    surviving target's parent directory (`P/<descendant>`), reject fail-closed.
/// 3. If ANY target's ancestor was an existing regular file on disk during
///    virtual-topology validation, that ancestor MUST be scheduled for deletion
///    by the patch (e.g. file-to-directory replacement `delete a`, `add a/b`).
fn validate_cross_section_conflicts(
    all_touched_targets: &HashSet<String>,
    symlink_targets: &HashSet<String>,
    pending_file_ancestors: &[(String, String)],
    results: &HashMap<String, SectionEntry>,
) -> Result<(), PatchPreparationError> {
    for target in all_touched_targets {
        let target_survives = results
            .get(target)
            .is_some_and(|entry| entry.content.is_some());
        for ancestor in strict_ancestors(target) {
            if symlink_targets.contains(ancestor) {
                return Err(PatchPreparationError::Invalid(format!(
                    "refusing symlink patch path '{target}': '{ancestor}' is targeted as a symlink by another section"
                )));
            }
            if target_survives
                && results
                    .get(ancestor)
                    .is_some_and(|entry| entry.content.is_some())
            {
                return Err(PatchPreparationError::Invalid(format!(
                    "refusing conflicting patch paths '{ancestor}' and '{target}': '{ancestor}' collides with parent directory of '{target}'"
                )));
            }
        }
    }
    for (file_ancestor, descendant_target) in pending_file_ancestors {
        let ancestor_deleted = results
            .get(file_ancestor)
            .is_some_and(|entry| entry.content.is_none());
        if !ancestor_deleted {
            return Err(PatchPreparationError::Invalid(format!(
                "refusing conflicting patch path '{descendant_target}': '{file_ancestor}' is an existing non-directory in the working tree"
            )));
        }
    }
    Ok(())
}

/// Parse and test-apply a patch against `workdir`, returning the final
/// contents for a later write. File sections targeting the same path are
/// applied in order against the preceding section's in-memory result.
///
/// PD-09 ②: beyond plain unified text diffs, git extended sections are
/// applied — `GIT binary patch` (literal and delta), `rename from`/`to`
/// (with or without content hunks), `copy from`/`to`, mode-only changes
/// (`old mode`/`new mode`), and `new file mode`/`deleted file mode`
/// annotations on content patches.
#[allow(dead_code)]
pub(crate) fn prepare_patch(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
) -> Result<PreparedPatch, PatchPreparationError> {
    prepare_patch_opts(patch_text, strip, workdir, None)
}

/// A resolver from a (possibly abbreviated) blob id in an `index` header
/// to the blob's bytes, when locally present (PD-09 ③). Scan or budget errors
/// are returned as `Err` so callers fail closed instead of treating them as an
/// absent base.
pub(crate) type BaseBlobResolver<'a> = &'a dyn Fn(&str) -> Result<Option<Vec<u8>>, String>;

enum BaseResolverMode<'a> {
    None,
    LocalBounded,
    Custom(BaseBlobResolver<'a>),
}

impl BaseResolverMode<'_> {
    fn resolve(
        &self,
        oid: &str,
        budget: &mut PatchMemoryBudget,
    ) -> Result<Option<Vec<u8>>, PatchPreparationError> {
        match self {
            BaseResolverMode::None => Ok(None),
            BaseResolverMode::LocalBounded => {
                let Some(bytes) = resolve_local_base_blob_bounded(oid, budget.remaining_decoded())
                    .map_err(PatchPreparationError::Invalid)?
                else {
                    return Ok(None);
                };
                budget
                    .charge_decoded(bytes.len() as u64, "three-way base blob")
                    .map_err(PatchPreparationError::Invalid)?;
                Ok(Some(bytes))
            }
            BaseResolverMode::Custom(resolver) => {
                let Some(bytes) = resolver(oid).map_err(PatchPreparationError::Invalid)? else {
                    return Ok(None);
                };
                budget
                    .charge_decoded(bytes.len() as u64, "three-way base blob")
                    .map_err(PatchPreparationError::Invalid)?;
                Ok(Some(bytes))
            }
        }
    }
}

/// [`prepare_patch`] with an optional three-way fallback: when a text
/// section does not apply and `resolve_base` finds the `index` header's
/// old blob locally, ours/base/theirs are merged instead — a clean merge
/// applies silently, a conflicting one keeps conflict markers in the
/// prepared content and records the target in `conflicted`.
///
/// Payloadless full-index binary sections stay on direct-apply semantics here
/// so shared callers like `am -3` are unaffected (WC-09b / DEFER-WC-04).
pub(crate) fn prepare_patch_opts(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolve_base: Option<BaseBlobResolver<'_>>,
) -> Result<PreparedPatch, PatchPreparationError> {
    let resolver_mode = match resolve_base {
        Some(resolver) => BaseResolverMode::Custom(resolver),
        None => BaseResolverMode::None,
    };
    prepare_patch_with_options_and_budget(
        patch_text,
        strip,
        workdir,
        resolver_mode,
        false,
        None,
        None,
        MAX_TOTAL_PATCH_DECODED_BYTES,
    )
}

/// `am`-dedicated entry point running the shared ADR-AP-03 preprocessing
/// pipeline (`quoted-prefix -> SVN delete metadata -> hunk validation ->
/// optional whitespace fix -> target/strip/directory/safety -> prepare`) with
/// optional `-C<n>` context matching and three-way fallback (`AM-05/06/07/10`).
pub(crate) fn prepare_patch_for_am(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolve_base: Option<BaseBlobResolver<'_>>,
    directory: Option<&str>,
    context: Option<usize>,
    whitespace: WhitespaceMode,
) -> Result<PreparedPatch, PatchPreparationError> {
    let base_preprocessed =
        preprocess_patch_pipeline(patch_text, strip, false, WhitespaceMode::Default)
            .map_err(PatchPreparationError::Invalid)?;
    let issues = match whitespace {
        WhitespaceMode::Default | WhitespaceMode::Nowarn => Vec::new(),
        WhitespaceMode::Warn
        | WhitespaceMode::Fix
        | WhitespaceMode::Strip
        | WhitespaceMode::Error
        | WhitespaceMode::ErrorAll => scan_patch_whitespace_issues(&base_preprocessed, strip)
            .map_err(PatchPreparationError::Invalid)?,
    };
    let (preprocessed, whitespace_warnings) = match whitespace {
        WhitespaceMode::Default | WhitespaceMode::Nowarn => (base_preprocessed, Vec::new()),
        WhitespaceMode::Warn => {
            let warnings = if issues.is_empty() {
                Vec::new()
            } else {
                let count = issues.len();
                let noun = if count == 1 { "line adds" } else { "lines add" };
                format_whitespace_diagnostics(
                    &issues,
                    None,
                    format!("warning: {count} {noun} whitespace errors."),
                )
            };
            (base_preprocessed, warnings)
        }
        WhitespaceMode::Fix | WhitespaceMode::Strip => {
            let fixed = fix_patch_whitespace(&base_preprocessed, strip)
                .map_err(PatchPreparationError::Invalid)?;
            let warnings = if issues.is_empty() {
                Vec::new()
            } else {
                let count = issues.len();
                let noun = if count == 1 { "line" } else { "lines" };
                format_whitespace_diagnostics(
                    &issues,
                    None,
                    format!("warning: {count} {noun} applied after fixing whitespace errors."),
                )
            };
            (fixed, warnings)
        }
        WhitespaceMode::Error | WhitespaceMode::ErrorAll => {
            if !issues.is_empty() {
                let count = issues.len();
                let noun = if count == 1 { "line adds" } else { "lines add" };
                let max_items = if whitespace == WhitespaceMode::Error {
                    Some(5)
                } else {
                    None
                };
                let diag = format_whitespace_diagnostics(
                    &issues,
                    max_items,
                    format!("error: {count} {noun} whitespace errors."),
                )
                .join("\n");
                return Err(PatchPreparationError::DoesNotApply(diag));
            }
            (base_preprocessed, Vec::new())
        }
    };
    let resolver_mode = match resolve_base {
        Some(resolver) => BaseResolverMode::Custom(resolver),
        None => BaseResolverMode::None,
    };
    let mut prepared = prepare_patch_with_context_and_budget(
        &preprocessed,
        strip,
        workdir,
        resolver_mode,
        false,
        directory,
        None,
        context,
        whitespace,
        MAX_TOTAL_PATCH_DECODED_BYTES,
    )?;
    prepared.whitespace_warnings = whitespace_warnings;
    Ok(prepared)
}

/// `apply`-dedicated entry point that enables three-way fallback on payloadless
/// full-index binary sections when `resolve_base` is provided (WC-09b) and
/// applies post-strip `--directory` projection (ADR-AP-01 / AP-08).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn prepare_patch_for_apply(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolve_base: Option<BaseBlobResolver<'_>>,
    directory: Option<&str>,
) -> Result<PreparedPatch, PatchPreparationError> {
    let allow_binary_threeway = resolve_base.is_some();
    let resolver_mode = match resolve_base {
        Some(resolver) => BaseResolverMode::Custom(resolver),
        None => BaseResolverMode::None,
    };
    prepare_patch_with_options_and_budget(
        patch_text,
        strip,
        workdir,
        resolver_mode,
        allow_binary_threeway,
        directory,
        None,
        MAX_TOTAL_PATCH_DECODED_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_patch_for_apply_inner(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    three_way: bool,
    directory: Option<&str>,
    cached_index: Option<&git_internal::internal::index::Index>,
    whitespace: WhitespaceMode,
    base_ws_rule: crate::command::diff::options::WhitespaceRule,
) -> Result<PreparedPatch, PatchPreparationError> {
    let resolver_mode = if three_way {
        BaseResolverMode::LocalBounded
    } else {
        BaseResolverMode::None
    };
    prepare_patch_with_context_and_budget_and_rule(
        patch_text,
        strip,
        workdir,
        resolver_mode,
        three_way,
        directory,
        cached_index,
        None,
        whitespace,
        base_ws_rule,
        MAX_TOTAL_PATCH_DECODED_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_patch_with_options_and_budget(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolver_mode: BaseResolverMode<'_>,
    allow_binary_threeway: bool,
    directory: Option<&str>,
    cached_index: Option<&git_internal::internal::index::Index>,
    budget_limit: usize,
) -> Result<PreparedPatch, PatchPreparationError> {
    prepare_patch_with_context_and_budget(
        patch_text,
        strip,
        workdir,
        resolver_mode,
        allow_binary_threeway,
        directory,
        cached_index,
        None,
        WhitespaceMode::Default,
        budget_limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_patch_with_context_and_budget(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolver_mode: BaseResolverMode<'_>,
    allow_binary_threeway: bool,
    directory: Option<&str>,
    cached_index: Option<&git_internal::internal::index::Index>,
    context: Option<usize>,
    whitespace: WhitespaceMode,
    budget_limit: usize,
) -> Result<PreparedPatch, PatchPreparationError> {
    prepare_patch_with_context_and_budget_and_rule(
        patch_text,
        strip,
        workdir,
        resolver_mode,
        allow_binary_threeway,
        directory,
        cached_index,
        context,
        whitespace,
        crate::command::diff::options::WhitespaceRule::default(),
        budget_limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_patch_with_context_and_budget_and_rule(
    patch_text: &str,
    strip: u32,
    workdir: &Path,
    resolver_mode: BaseResolverMode<'_>,
    allow_binary_threeway: bool,
    directory: Option<&str>,
    cached_index: Option<&git_internal::internal::index::Index>,
    context: Option<usize>,
    whitespace: WhitespaceMode,
    base_ws_rule: crate::command::diff::options::WhitespaceRule,
    budget_limit: usize,
) -> Result<PreparedPatch, PatchPreparationError> {
    let invalid = PatchPreparationError::Invalid;
    let normalized_dir = normalize_optional_directory(directory).map_err(invalid)?;
    let dir_ref = normalized_dir.as_deref();
    let root = beneath::open_root(workdir)
        .map_err(|error| invalid(format!("cannot open working tree root: {error}")))?;
    let mut order: Vec<String> = Vec::new();
    let mut results: HashMap<String, SectionEntry> = HashMap::new();
    let mut all_touched_targets: HashSet<String> = HashSet::new();
    let mut symlink_targets: HashSet<String> = HashSet::new();
    let mut pending_file_ancestors: Vec<(String, String)> = Vec::new();
    let mut conflicted: Vec<String> = Vec::new();
    let mut clean_merges: Vec<String> = Vec::new();
    let mut conflict_side_map: HashMap<String, ConflictSides> = HashMap::new();
    let mut budget = PatchMemoryBudget::new(budget_limit);

    // Validate `target` against lexical containment and the current (possibly
    // virtually-mutated) worktree topology:
    // - Never follows or traverses any existing symlink component.
    // - If an ancestor prefix is an existing non-symlink regular file on disk,
    //   records `(prefix, target)` in `pending_file_ancestors` so a patch that
    //   deletes `prefix` and creates `prefix/child` succeeds (while any patch
    //   that leaves `prefix` intact is rejected by `validate_cross_section_conflicts`).
    // - In `--cached` mode, worktree entries are not touched; lexical containment
    //   and index/cross-section conflict checks govern path safety.
    fn validate_target_virtual(
        target: &str,
        workdir: &Path,
        root: &fs::File,
        cached_index: Option<&git_internal::internal::index::Index>,
        pending_file_ancestors: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        resolve_safe(target, workdir)?;
        if cached_index.is_some() {
            return Ok(());
        }
        let mut prefix = String::new();
        let components: Vec<&str> = target.split('/').collect();
        for (idx, component) in components.iter().enumerate() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(component);
            let is_last = idx + 1 == components.len();
            match beneath::lstat_beneath(root, Path::new(&prefix)) {
                Ok(stat) if stat.is_symlink => {
                    return Err(format!(
                        "refusing symlink patch path '{target}': '{prefix}' is a symlink"
                    ));
                }
                Ok(stat) if stat.is_dir => {}
                Ok(_) => {
                    if !is_last {
                        pending_file_ancestors.push((prefix, target.to_string()));
                    }
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(format!("cannot inspect patch path '{prefix}': {error}"));
                }
            }
        }
        Ok(())
    }

    // Load a target's current bytes: borrow from the in-memory chain with zero
    // cloning first, then fall back to the index (for `--cached`) or disk
    // strictly beneath `root` without following symlinks or blocking on
    // special files.
    #[allow(clippy::too_many_arguments)]
    fn load_base<'a>(
        root: &fs::File,
        workdir: &Path,
        cached_index: Option<&git_internal::internal::index::Index>,
        results: &'a HashMap<String, SectionEntry>,
        symlink_targets: &mut HashSet<String>,
        budget: &mut PatchMemoryBudget,
        target: &str,
        clean_eol: bool,
    ) -> Result<(Cow<'a, [u8]>, Option<fs::Permissions>), PatchPreparationError> {
        if let Some(entry) = results.get(target) {
            return match &entry.content {
                Some(bytes) => Ok((Cow::Borrowed(bytes.as_slice()), entry.permissions.clone())),
                None => Err(PatchPreparationError::DoesNotApply(format!(
                    "patch target '{target}' was deleted by an earlier section"
                ))),
            };
        }
        if let Some(index) = cached_index {
            let Some(entry) = index.get(target, 0) else {
                return Err(PatchPreparationError::DoesNotApply(format!(
                    "cannot inspect patch target '{target}': not in index"
                )));
            };
            if entry.mode & 0o170000 == 0o120000 {
                symlink_targets.insert(target.to_string());
            }
            let bytes = load_blob_bounded(&entry.hash, budget.remaining_decoded()).map_err(
                |err| match err {
                    BoundedBlobError::TooLarge(msg) => PatchPreparationError::Invalid(msg),
                    BoundedBlobError::NotFound(msg) => PatchPreparationError::DoesNotApply(
                        format!("cannot read indexed blob for '{target}': {msg}"),
                    ),
                    BoundedBlobError::Other(msg) => PatchPreparationError::Invalid(format!(
                        "cannot read indexed blob for '{target}': {msg}"
                    )),
                },
            )?;
            budget
                .charge_decoded(bytes.len() as u64, "indexed patch base blob")
                .map_err(PatchPreparationError::Invalid)?;
            return Ok((Cow::Owned(bytes), None));
        }
        let rel = Path::new(target);
        let stat = beneath::lstat_beneath(root, rel).map_err(|error| {
            PatchPreparationError::DoesNotApply(format!(
                "cannot inspect patch target '{target}': {error}"
            ))
        })?;
        // A symlink's patchable content is its TARGET path, never the
        // linked-to file's bytes. Reject non-regular special files (FIFOs,
        // sockets, devices, directories) immediately without opening them.
        // Preflight `stat.len` against the shared memory budget BEFORE reading
        // and bound the read so oversized worktree files fail closed without
        // unbounded allocation.
        let bytes = if stat.is_symlink {
            budget
                .check_decoded_fits(stat.len, "worktree patch base")
                .map_err(PatchPreparationError::Invalid)?;
            let target_bytes = beneath::read_symlink_beneath(root, rel).map_err(|error| {
                PatchPreparationError::DoesNotApply(format!(
                    "cannot read symlink patch target '{target}': {error}"
                ))
            })?;
            budget
                .charge_decoded(target_bytes.len() as u64, "worktree patch base")
                .map_err(PatchPreparationError::Invalid)?;
            target_bytes
        } else if !stat.is_file {
            return Err(PatchPreparationError::DoesNotApply(format!(
                "cannot read patch target '{target}': path is not a regular file"
            )));
        } else {
            budget
                .check_decoded_fits(stat.len, "worktree patch base")
                .map_err(PatchPreparationError::Invalid)?;
            let limit = budget.remaining_decoded();
            let file_bytes =
                beneath::read_file_beneath_bounded(root, rel, limit).map_err(|error| {
                    if error.kind() == io::ErrorKind::InvalidData
                        && error.to_string().contains("exceeds maximum allowed")
                    {
                        PatchPreparationError::Invalid(budget.limit_error("worktree patch base"))
                    } else {
                        PatchPreparationError::DoesNotApply(format!(
                            "cannot read patch target '{target}': {error}"
                        ))
                    }
                })?;
            budget
                .charge_decoded(file_bytes.len() as u64, "worktree patch base")
                .map_err(PatchPreparationError::Invalid)?;
            if clean_eol {
                crate::utils::worktree_conversion::clean_worktree_eol_bytes_beneath(
                    workdir,
                    root,
                    rel,
                    file_bytes,
                    crate::utils::worktree_conversion::current_eol_config(),
                )
                .map_err(|error| {
                    PatchPreparationError::DoesNotApply(format!(
                        "cannot clean line endings for patch target '{target}': {error}"
                    ))
                })?
            } else {
                file_bytes
            }
        };
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt;
            Some(fs::Permissions::from_mode(stat.mode))
        };
        #[cfg(not(unix))]
        let permissions = None;
        Ok((Cow::Owned(bytes), permissions))
    }

    fn assert_absent(
        root: &fs::File,
        cached_index: Option<&git_internal::internal::index::Index>,
        results: &HashMap<String, SectionEntry>,
        target: &str,
    ) -> Result<(), PatchPreparationError> {
        match results.get(target) {
            Some(entry) if entry.content.is_some() => {
                return Err(PatchPreparationError::DoesNotApply(format!(
                    "new-file patch target '{target}' already exists"
                )));
            }
            Some(_) => return Ok(()), // deleted earlier in this patch
            None => {}
        }
        if let Some(index) = cached_index {
            return if index.get(target, 0).is_some() {
                Err(PatchPreparationError::DoesNotApply(format!(
                    "new-file patch target '{target}' already exists"
                )))
            } else {
                Ok(())
            };
        }
        match beneath::lstat_beneath(root, Path::new(target)) {
            Ok(_) => Err(PatchPreparationError::DoesNotApply(format!(
                "new-file patch target '{target}' already exists"
            ))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                // If a strict ancestor on disk is a non-symlink regular file
                // (recorded in `pending_file_ancestors` and verified deleted in
                // `validate_cross_section_conflicts`), then `target` is absent.
                for ancestor in strict_ancestors(target) {
                    match beneath::lstat_beneath(root, Path::new(ancestor)) {
                        Ok(stat) if stat.is_symlink => {
                            return Err(PatchPreparationError::Invalid(format!(
                                "refusing symlink patch path '{target}': '{ancestor}' is a symlink"
                            )));
                        }
                        Ok(stat) if stat.is_dir => continue,
                        Ok(stat) if stat.is_file => return Ok(()),
                        Ok(_) | Err(_) => break,
                    }
                }
                Err(PatchPreparationError::Invalid(format!(
                    "cannot inspect patch target '{target}': {error}"
                )))
            }
            Err(error) => Err(PatchPreparationError::Invalid(format!(
                "cannot inspect patch target '{target}': {error}"
            ))),
        }
    }

    fn store_entry(
        order: &mut Vec<String>,
        results: &mut HashMap<String, SectionEntry>,
        all_touched_targets: &mut HashSet<String>,
        symlink_targets: &mut HashSet<String>,
        budget: &mut PatchMemoryBudget,
        target: String,
        entry: SectionEntry,
    ) -> Result<(), PatchPreparationError> {
        all_touched_targets.insert(target.clone());
        if entry.content.is_some() && entry.mode.is_some_and(|mode| mode & 0o170000 == 0o120000) {
            symlink_targets.insert(target.clone());
        }
        let prev_len = results
            .get(&target)
            .and_then(|existing| existing.content.as_ref())
            .map_or(0, Vec::len);
        let new_len = entry.content.as_ref().map_or(0, Vec::len);
        budget
            .update_retained(prev_len, new_len)
            .map_err(PatchPreparationError::Invalid)?;
        if !results.contains_key(&target) {
            order.push(target.clone());
        }
        results.insert(target, entry);
        Ok(())
    }

    fn store_conflict_sides(
        conflict_side_map: &mut HashMap<String, ConflictSides>,
        budget: &mut PatchMemoryBudget,
        target: String,
        sides: ConflictSides,
    ) -> Result<(), PatchPreparationError> {
        let prev_len = conflict_side_map
            .get(&target)
            .map_or(0, |s| s.base.len() + s.ours.len() + s.theirs.len());
        let new_len = sides.base.len() + sides.ours.len() + sides.theirs.len();
        budget
            .update_retained(prev_len, new_len)
            .map_err(PatchPreparationError::Invalid)?;
        conflict_side_map.insert(target, sides);
        Ok(())
    }

    for section in split_file_patches(patch_text) {
        let section = normalize_section_quoted_prefixes(&section).map_err(invalid)?;
        let section = section.as_ref();
        let mut headers =
            parse_section_headers_with_budget(section, strip, &mut budget).map_err(invalid)?;

        if headers.binary_marker && headers.binary.is_none() {
            let target = headers
                .single_target(section, strip, dir_ref)
                .map_err(invalid)?;
            validate_target_virtual(
                &target,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            let (current, permissions) = load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &target,
                headers.binary.is_none(),
            )?;
            let (Some(pre), Some(post)) =
                (headers.index_old.as_deref(), headers.index_new.as_deref())
            else {
                return Err(invalid(format!(
                    "binary patch for '{target}' carries no payload and lacks a full index line"
                )));
            };
            let pre_oid = crate::internal::object_format::parse_repo_oid(pre)
                .map_err(|error| invalid(error.to_string()))?;
            let post_oid = crate::internal::object_format::parse_repo_oid(post)
                .map_err(|error| invalid(error.to_string()))?;
            let kind = git_internal::hash::get_hash_kind();
            let zero_oid = git_internal::hash::ObjectHash::zero_str(kind);
            let current_oid = git_internal::hash::ObjectHash::from_type_and_data(
                git_internal::internal::object::types::ObjectType::Blob,
                current.as_ref(),
            );
            let content = if current_oid == pre_oid {
                drop(current);
                if post_oid.to_string() == zero_oid {
                    None
                } else {
                    let bytes = load_blob_bounded(&post_oid, budget.remaining_decoded()).map_err(
                        |error| match error {
                            BoundedBlobError::TooLarge(msg) => PatchPreparationError::Invalid(msg),
                            BoundedBlobError::NotFound(msg) => {
                                PatchPreparationError::DoesNotApply(format!(
                                    "binary patch postimage for '{target}' is not available: {msg}"
                                ))
                            }
                            BoundedBlobError::Other(msg) => PatchPreparationError::Invalid(
                                format!("cannot read binary patch postimage for '{target}': {msg}"),
                            ),
                        },
                    )?;
                    budget
                        .charge_decoded(bytes.len() as u64, "binary patch postimage")
                        .map_err(invalid)?;
                    Some(bytes)
                }
            } else if allow_binary_threeway {
                let Some(base_bytes) = resolver_mode.resolve(pre, &mut budget)? else {
                    return Err(PatchPreparationError::DoesNotApply(format!(
                        "binary patch preimage for '{target}' is not available for three-way merge"
                    )));
                };
                if post_oid.to_string() == zero_oid {
                    return Err(PatchPreparationError::DoesNotApply(format!(
                        "binary patch preimage for '{target}' does not match the current contents"
                    )));
                }
                let Some(post_bytes) = resolver_mode.resolve(post, &mut budget)? else {
                    return Err(PatchPreparationError::DoesNotApply(format!(
                        "binary patch postimage for '{target}' is not available for three-way merge"
                    )));
                };
                if current.as_ref() == post_bytes.as_slice() {
                    drop(current);
                    clean_merges.push(target.clone());
                    Some(post_bytes)
                } else {
                    // Binary content conflict: keep ours in worktree and record
                    // base/ours/theirs for index stages 1/2/3.
                    let extra_clone = if matches!(current, Cow::Borrowed(_)) {
                        current
                            .len()
                            .checked_mul(2)
                            .ok_or_else(|| invalid(budget.limit_error("binary conflict sides")))?
                    } else {
                        current.len()
                    };
                    budget
                        .check_live_fits(extra_clone, "binary conflict sides")
                        .map_err(invalid)?;
                    let ours = current.into_owned();
                    let ours_side = ours.clone();
                    conflicted.push(target.clone());
                    store_conflict_sides(
                        &mut conflict_side_map,
                        &mut budget,
                        target.clone(),
                        ConflictSides {
                            base: base_bytes,
                            ours: ours_side,
                            theirs: post_bytes,
                            base_mode: headers.old_mode.or(headers.index_mode),
                            theirs_mode: headers
                                .new_mode
                                .or(headers.new_file_mode)
                                .or(headers.index_mode)
                                .or(headers.old_mode),
                        },
                    )?;
                    Some(ours)
                }
            } else {
                return Err(PatchPreparationError::DoesNotApply(format!(
                    "binary patch preimage for '{target}' does not match the current contents"
                )));
            };
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                target,
                SectionEntry {
                    content,
                    permissions,
                    mode: headers.new_mode.or(headers.old_mode),
                    mode_only: false,
                    is_binary: false,
                },
            )?;
            continue;
        }

        // ---- Rename / copy sections (optional content hunks or binary). ----
        if let (Some(from), Some(to)) = headers.rename_pair(dir_ref) {
            validate_target_virtual(
                &from,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            validate_target_virtual(
                &to,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            all_touched_targets.insert(from.clone());
            all_touched_targets.insert(to.clone());
            let from_was_symlink = symlink_targets.contains(&from)
                || results
                    .get(&from)
                    .and_then(|entry| entry.mode)
                    .is_some_and(|mode| mode & 0o170000 == 0o120000);
            let is_binary =
                headers.binary.is_some() || results.get(&from).is_some_and(|entry| entry.is_binary);
            let (base, permissions) = load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &from,
                !is_binary,
            )?;
            assert_absent(&root, cached_index, &results, &to)?;
            let applied = apply_section_content(
                section,
                &mut headers,
                base,
                &to,
                &resolver_mode,
                context,
                whitespace,
                base_ws_rule,
                &mut budget,
            )
            .map_err(map_reason)?;
            let content = applied.content;
            let mode = applied
                .mode
                .or_else(|| results.get(&from).and_then(|entry| entry.mode));
            if from_was_symlink && !mode.is_some_and(|m| m & 0o170000 != 0o120000) {
                symlink_targets.insert(to.clone());
            }
            if applied.conflicted {
                conflicted.push(to.clone());
            }
            if applied.clean_merge {
                clean_merges.push(to.clone());
            }
            if let Some(mut sides) = applied.conflict_sides {
                sides.theirs_mode = sides.theirs_mode.or(mode);
                store_conflict_sides(&mut conflict_side_map, &mut budget, to.clone(), sides)?;
            }
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                from,
                SectionEntry {
                    content: None,
                    permissions: None,
                    mode: None,
                    mode_only: false,
                    is_binary: false,
                },
            )?;
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                to,
                SectionEntry {
                    content: Some(content),
                    permissions,
                    mode,
                    mode_only: false,
                    is_binary,
                },
            )?;
            continue;
        }
        if let (Some(from), Some(to)) = headers.copy_pair(dir_ref) {
            validate_target_virtual(
                &from,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            validate_target_virtual(
                &to,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            all_touched_targets.insert(from.clone());
            all_touched_targets.insert(to.clone());
            let from_was_symlink = symlink_targets.contains(&from)
                || results
                    .get(&from)
                    .and_then(|entry| entry.mode)
                    .is_some_and(|mode| mode & 0o170000 == 0o120000);
            let is_binary =
                headers.binary.is_some() || results.get(&from).is_some_and(|entry| entry.is_binary);
            let (base, permissions) = load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &from,
                !is_binary,
            )?;
            assert_absent(&root, cached_index, &results, &to)?;
            let applied = apply_section_content(
                section,
                &mut headers,
                base,
                &to,
                &resolver_mode,
                context,
                whitespace,
                base_ws_rule,
                &mut budget,
            )
            .map_err(map_reason)?;
            let content = applied.content;
            let mode = applied
                .mode
                .or_else(|| results.get(&from).and_then(|entry| entry.mode));
            if from_was_symlink && !mode.is_some_and(|m| m & 0o170000 != 0o120000) {
                symlink_targets.insert(to.clone());
            }
            if applied.conflicted {
                conflicted.push(to.clone());
            }
            if applied.clean_merge {
                clean_merges.push(to.clone());
            }
            if let Some(mut sides) = applied.conflict_sides {
                sides.theirs_mode = sides.theirs_mode.or(mode);
                store_conflict_sides(&mut conflict_side_map, &mut budget, to.clone(), sides)?;
            }
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                to,
                SectionEntry {
                    content: Some(content),
                    permissions,
                    mode,
                    mode_only: false,
                    is_binary,
                },
            )?;
            continue;
        }

        // ---- Non-rename cross-path sections (e.g. `diff --no-index pre post`:
        // `diff --git a/pre b/post` with neither side `/dev/null` and no
        // `rename from`/`copy from` headers; DFP-22 / #856). ----
        if let Some((from, to)) = headers
            .cross_path_pair(section, strip, dir_ref)
            .map_err(PatchPreparationError::Invalid)?
        {
            validate_target_virtual(
                &from,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            validate_target_virtual(
                &to,
                workdir,
                &root,
                cached_index,
                &mut pending_file_ancestors,
            )
            .map_err(invalid)?;
            all_touched_targets.insert(from.clone());
            all_touched_targets.insert(to.clone());
            let from_was_symlink = symlink_targets.contains(&from)
                || results
                    .get(&from)
                    .and_then(|entry| entry.mode)
                    .is_some_and(|mode| mode & 0o170000 == 0o120000);
            let is_binary =
                headers.binary.is_some() || results.get(&from).is_some_and(|entry| entry.is_binary);
            let (base, permissions) = load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &from,
                !is_binary,
            )?;
            let applied = apply_section_content(
                section,
                &mut headers,
                base,
                &to,
                &resolver_mode,
                context,
                whitespace,
                base_ws_rule,
                &mut budget,
            )
            .map_err(map_reason)?;
            let content = applied.content;
            let mode = applied
                .mode
                .or_else(|| results.get(&from).and_then(|entry| entry.mode));
            if from_was_symlink && !mode.is_some_and(|m| m & 0o170000 != 0o120000) {
                symlink_targets.insert(to.clone());
            }
            if applied.conflicted {
                conflicted.push(to.clone());
            }
            if applied.clean_merge {
                clean_merges.push(to.clone());
            }
            if let Some(mut sides) = applied.conflict_sides {
                sides.theirs_mode = sides.theirs_mode.or(mode);
                store_conflict_sides(&mut conflict_side_map, &mut budget, to.clone(), sides)?;
            }
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                to,
                SectionEntry {
                    content: Some(content),
                    permissions,
                    mode,
                    mode_only: false,
                    is_binary,
                },
            )?;
            continue;
        }

        // ---- Single-target sections. ----
        let target = headers
            .single_target(section, strip, dir_ref)
            .map_err(PatchPreparationError::Invalid)?;
        validate_target_virtual(
            &target,
            workdir,
            &root,
            cached_index,
            &mut pending_file_ancestors,
        )
        .map_err(PatchPreparationError::Invalid)?;

        // Content-less sections: empty-file creation/deletion (git emits
        // no hunks for a zero-byte file) and mode-only changes.
        if !headers.has_hunks && headers.binary.is_none() {
            if let Some(new_file_mode) = headers.new_file_mode {
                if new_file_mode & 0o170000 == 0o120000 {
                    return Err(invalid(format!(
                        "empty symlink patch for '{target}' carries no target"
                    )));
                }
                assert_absent(&root, cached_index, &results, &target)?;
                store_entry(
                    &mut order,
                    &mut results,
                    &mut all_touched_targets,
                    &mut symlink_targets,
                    &mut budget,
                    target,
                    SectionEntry {
                        content: Some(Vec::new()),
                        permissions: None,
                        mode: Some(new_file_mode),
                        mode_only: false,
                        is_binary: false,
                    },
                )?;
                continue;
            }
            if headers.deleted_file_mode.is_some() || headers.svn_empty_delete_target.is_some() {
                let (bytes, _permissions) = load_base(
                    &root,
                    workdir,
                    cached_index,
                    &results,
                    &mut symlink_targets,
                    &mut budget,
                    &target,
                    headers.binary.is_none(),
                )?;
                let is_empty = bytes.is_empty();
                drop(bytes);
                if !is_empty {
                    return Err(PatchPreparationError::DoesNotApply(format!(
                        "deletion patch did not remove all content from '{target}'"
                    )));
                }
                store_entry(
                    &mut order,
                    &mut results,
                    &mut all_touched_targets,
                    &mut symlink_targets,
                    &mut budget,
                    target,
                    SectionEntry {
                        content: None,
                        permissions: None,
                        mode: None,
                        mode_only: false,
                        is_binary: false,
                    },
                )?;
                continue;
            }
            let (Some(_old), Some(new_mode)) = (headers.old_mode, headers.new_mode) else {
                return Err(invalid(format!(
                    "patch section for '{target}' carries no content and no mode change"
                )));
            };
            if let Some(existing) = results.get_mut(&target) {
                if existing.content.is_none() {
                    return Err(PatchPreparationError::DoesNotApply(format!(
                        "patch target '{target}' was deleted by an earlier section"
                    )));
                }
                existing.mode = Some(new_mode);
                all_touched_targets.insert(target.clone());
                if new_mode & 0o170000 == 0o120000 {
                    symlink_targets.insert(target);
                }
                continue;
            }
            let (bytes, permissions) = load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &target,
                headers.binary.is_none(),
            )?;
            let bytes = bytes.into_owned();
            store_entry(
                &mut order,
                &mut results,
                &mut all_touched_targets,
                &mut symlink_targets,
                &mut budget,
                target,
                SectionEntry {
                    content: Some(bytes),
                    permissions,
                    mode: Some(new_mode),
                    mode_only: true,
                    is_binary: false,
                },
            )?;
            continue;
        }

        let is_binary = headers.binary.is_some();
        let is_new_file = headers.is_new_file(section);
        let is_deletion = headers.is_deletion(section);
        let (base, permissions) = if is_new_file {
            assert_absent(&root, cached_index, &results, &target)?;
            (Cow::Owned(Vec::new()), None)
        } else {
            load_base(
                &root,
                workdir,
                cached_index,
                &results,
                &mut symlink_targets,
                &mut budget,
                &target,
                !is_binary,
            )?
        };

        let applied = apply_section_content(
            section,
            &mut headers,
            base,
            &target,
            &resolver_mode,
            context,
            whitespace,
            base_ws_rule,
            &mut budget,
        )
        .map_err(map_reason)?;
        let content = applied.content;
        let mode = applied.mode;
        if applied.conflicted {
            conflicted.push(target.clone());
        }
        if applied.clean_merge {
            clean_merges.push(target.clone());
        }
        // A later content section on the same path must not drop an
        // earlier section's mode override (chained chmod + edit).
        let mode = mode.or_else(|| results.get(&target).and_then(|entry| entry.mode));
        if let Some(mut sides) = applied.conflict_sides {
            sides.theirs_mode = sides.theirs_mode.or(mode);
            store_conflict_sides(&mut conflict_side_map, &mut budget, target.clone(), sides)?;
        }
        if is_deletion && !content.is_empty() {
            return Err(PatchPreparationError::DoesNotApply(format!(
                "deletion patch did not remove all content from '{target}'"
            )));
        }
        store_entry(
            &mut order,
            &mut results,
            &mut all_touched_targets,
            &mut symlink_targets,
            &mut budget,
            target,
            SectionEntry {
                content: if is_deletion { None } else { Some(content) },
                permissions,
                mode,
                mode_only: false,
                is_binary,
            },
        )?;
    }

    validate_cross_section_conflicts(
        &all_touched_targets,
        &symlink_targets,
        &pending_file_ancestors,
        &results,
    )?;

    let files = order
        .into_iter()
        .filter_map(|target| {
            results.remove(&target).map(|entry| PreparedFile {
                target,
                content: entry.content,
                permissions: entry.permissions,
                mode: entry.mode,
                mode_only: entry.mode_only,
                is_binary: entry.is_binary,
            })
        })
        .collect();
    Ok(PreparedPatch {
        workdir: workdir.to_path_buf(),
        files,
        conflicted,
        clean_merges,
        conflict_sides: conflict_side_map,
        whitespace_warnings: Vec::new(),
    })
}

/// Map a section-application failure string onto the preparation error
/// kind: content mismatches are "does not apply", everything else is
/// invalid input.
fn map_reason(reason: SectionApplyError) -> PatchPreparationError {
    match reason {
        SectionApplyError::DoesNotApply(message) => PatchPreparationError::DoesNotApply(message),
        SectionApplyError::Invalid(message) => PatchPreparationError::Invalid(message),
    }
}

pub(crate) enum SectionApplyError {
    Invalid(String),
    DoesNotApply(String),
}

enum DeltaApplyError {
    BudgetExceeded(String),
    DoesNotApply(String),
}

enum BoundedBlobError {
    NotFound(String),
    TooLarge(String),
    Other(String),
}

/// Produce a section's final bytes from `base`: text hunks through the
/// diffy engine (UTF-8 required), binary sections through the literal /
/// delta decoder. Returns the bytes, the git-mode override, and whether
/// the three-way fallback left conflict markers in the bytes.
pub(crate) struct SectionApplied {
    pub content: Vec<u8>,
    pub mode: Option<u32>,
    pub conflicted: bool,
    pub clean_merge: bool,
    pub conflict_sides: Option<ConflictSides>,
}

fn patch_output_expected_bound(base_len: usize, patch: &diffy::Patch<'_, str>) -> Option<usize> {
    let mut inserted: usize = 0;
    let mut deleted: usize = 0;
    for hunk in patch.hunks() {
        for line in hunk.lines() {
            match line {
                diffy::Line::Insert(text) => {
                    inserted = inserted.checked_add(text.len())?;
                }
                diffy::Line::Delete(text) => {
                    deleted = deleted.checked_add(text.len())?;
                }
                diffy::Line::Context(_) => {}
            }
        }
    }
    base_len.saturating_sub(deleted).checked_add(inserted)
}

/// Apply a parsed text patch with optional `-C<n>` context matching and
/// `--whitespace=fix` blank-at-eof stripping.
///
/// - When `context == None` and `whitespace == Default`, delegates directly to
///   `diffy::apply`.
/// - When `context == Some(p_context)`, tries full context first and then
///   reduces outer leading/trailing context symmetrically down to `p_context`
///   (never below `p_context` and never below what the hunk contains).
/// - Pure-context (zero-change) hunks are rejected; every deleted (`-`) and
///   internal context line must match byte-for-byte; and pure-insertion hunks
///   trimmed to 0 outer context (`-C0`) are strictly bounded to valid
///   in-range target/BOF/EOF positions (never out of bounds past EOF).
fn apply_text_patch(
    base_text: &str,
    patch: &diffy::Patch<'_, str>,
    context: Option<usize>,
    fix_blank_at_eof: bool,
) -> Result<String, ()> {
    if !base_text.is_empty()
        && patch.hunks().iter().any(|hunk| {
            hunk.old_range().start() == 0
                && hunk.old_range().is_empty()
                && !hunk.new_range().is_empty()
        })
    {
        return Err(());
    }
    if context.is_none() && !fix_blank_at_eof {
        return diffy::apply(base_text, patch).map_err(|_| ());
    }
    if context.is_some()
        && !fix_blank_at_eof
        && let Ok(applied) = diffy::apply(base_text, patch)
    {
        return Ok(applied);
    }

    let hunks = patch.hunks();
    if hunks.is_empty() {
        return Ok(base_text.to_string());
    }

    let mut lines: Vec<&str> = base_text.split_inclusive('\n').collect();
    let mut line_delta: isize = 0;
    let mut min_pos: usize = 0;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let is_last_hunk = hunk_idx + 1 == hunks.len();
        let hunk_lines = hunk.lines();
        let leading = hunk_lines
            .iter()
            .take_while(|line| matches!(line, diffy::Line::Context(_)))
            .count();
        if leading == hunk_lines.len() {
            // Empty-change / pure-context hunk is never allowed to match arbitrarily.
            return Err(());
        }
        let trailing = hunk_lines
            .iter()
            .rev()
            .take_while(|line| matches!(line, diffy::Line::Context(_)))
            .count();

        let orig_old_start = hunk.old_range().start();
        let base_pos_signed = (orig_old_start.saturating_sub(1) as isize)
            .checked_add(line_delta)
            .ok_or(())?;

        let min_context = context.unwrap_or(usize::MAX);
        let mut cur_lead = leading;
        let mut cur_trail = trailing;

        let matched = loop {
            let trim_lead = leading - cur_lead;
            let trim_trail = trailing - cur_trail;
            let active = &hunk_lines[trim_lead..hunk_lines.len() - trim_trail];

            let mut preimage: Vec<&str> = Vec::with_capacity(active.len());
            let mut postimage: Vec<&str> = Vec::with_capacity(active.len());
            for line in active {
                match line {
                    diffy::Line::Context(text) => {
                        preimage.push(text);
                        postimage.push(text);
                    }
                    diffy::Line::Delete(text) => preimage.push(text),
                    diffy::Line::Insert(text) => postimage.push(text),
                }
            }

            let target_signed = base_pos_signed.checked_add(trim_lead as isize).ok_or(())?;

            let found_pos = if preimage.is_empty() {
                if orig_old_start == 0 {
                    if lines.is_empty() && trim_lead == 0 && min_pos == 0 {
                        Some(0)
                    } else {
                        None
                    }
                } else if target_signed >= 0 {
                    let insert_pos = target_signed as usize;
                    if insert_pos >= min_pos && insert_pos <= lines.len() {
                        Some(insert_pos)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else if preimage.len() <= lines.len() && min_pos + preimage.len() <= lines.len() {
                let max_pos = lines.len() - preimage.len();
                let center = target_signed.clamp(min_pos as isize, max_pos as isize) as usize;
                if lines[center..center + preimage.len()] == preimage[..] {
                    Some(center)
                } else {
                    let max_delta = center.saturating_sub(min_pos).max(max_pos - center);
                    let mut pos_hit = None;
                    for delta in 1..=max_delta {
                        if let Some(before) = center.checked_sub(delta)
                            && before >= min_pos
                            && lines[before..before + preimage.len()] == preimage[..]
                        {
                            pos_hit = Some(before);
                            break;
                        }
                        if let Some(after) = center.checked_add(delta)
                            && after <= max_pos
                            && lines[after..after + preimage.len()] == preimage[..]
                        {
                            pos_hit = Some(after);
                            break;
                        }
                    }
                    pos_hit
                }
            } else {
                None
            };

            if let Some(pos) = found_pos {
                break Some((pos, preimage.len(), postimage, cur_trail));
            }

            if cur_lead <= min_context && cur_trail <= min_context {
                break None;
            }
            let prev_lead = cur_lead;
            let prev_trail = cur_trail;
            if cur_lead > min_context && prev_lead >= prev_trail {
                cur_lead -= 1;
            }
            if cur_trail > min_context && prev_trail >= prev_lead {
                cur_trail -= 1;
            }
        };

        let Some((pos, pre_len, mut postimage, matched_trail)) = matched else {
            return Err(());
        };

        // `--whitespace=fix`/`strip` `blank-at-eof`: when the final hunk reaches EOF
        // with zero trailing context, strip trailing newly-added blank lines.
        if fix_blank_at_eof && is_last_hunk && matched_trail == 0 && pos + pre_len == lines.len() {
            let trailing_added = hunk_lines
                .iter()
                .rev()
                .take_while(|line| matches!(line, diffy::Line::Insert(_)))
                .count();
            let mut remaining_added = trailing_added;
            while remaining_added > 0
                && postimage
                    .last()
                    .is_some_and(|line| matches!(*line, "\n" | "\r\n" | ""))
            {
                postimage.pop();
                remaining_added -= 1;
            }
        }

        let post_len = postimage.len();
        lines.splice(pos..pos + pre_len, postimage);
        line_delta = line_delta
            .checked_add((post_len as isize) - (pre_len as isize))
            .ok_or(())?;
        min_pos = pos + post_len;
    }

    let total_len: usize = lines.iter().map(|line| line.len()).sum();
    let mut result = String::with_capacity(total_len);
    for line in lines {
        result.push_str(line);
    }
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn apply_section_content(
    section: &str,
    headers: &mut SectionHeaders,
    base: Cow<'_, [u8]>,
    target: &str,
    resolver_mode: &BaseResolverMode<'_>,
    context: Option<usize>,
    whitespace: WhitespaceMode,
    base_ws_rule: crate::command::diff::options::WhitespaceRule,
    budget: &mut PatchMemoryBudget,
) -> Result<SectionApplied, SectionApplyError> {
    let mode = headers
        .new_mode
        .or(headers.new_file_mode)
        .filter(|mode| matches!(mode & 0o170000, 0o100000 | 0o120000));
    if let Some(binary) = headers.binary.take() {
        let bytes = match binary {
            BinaryHunk::Literal { size, data } => {
                if data.len() as u64 != size {
                    return Err(SectionApplyError::Invalid(format!(
                        "binary literal for '{target}' declares {size} bytes but carries {}",
                        data.len()
                    )));
                }
                data
            }
            BinaryHunk::Delta { size, data } => {
                if data.len() as u64 != size {
                    return Err(SectionApplyError::Invalid(format!(
                        "binary delta for '{target}' declares {size} bytes but carries {}",
                        data.len()
                    )));
                }
                // Preimage verification (git parity): a delta generated
                // from a different base of the SAME length would corrupt
                // silently — the `index` header's old blob id must match
                // the current content.
                if let Some(expected) = headers.index_old.as_deref() {
                    let actual = git_internal::hash::ObjectHash::from_type_and_data(
                        git_internal::internal::object::types::ObjectType::Blob,
                        base.as_ref(),
                    )
                    .to_string();
                    if !actual.starts_with(expected) {
                        return Err(SectionApplyError::DoesNotApply(format!(
                            "current content of '{target}' does not match the binary patch's \
                             recorded preimage {expected}"
                        )));
                    }
                }
                apply_git_delta(base.as_ref(), &data, budget).map_err(|err| match err {
                    DeltaApplyError::BudgetExceeded(reason) => SectionApplyError::Invalid(reason),
                    DeltaApplyError::DoesNotApply(reason) => SectionApplyError::DoesNotApply(
                        format!("binary delta does not apply to '{target}': {reason}"),
                    ),
                })?
            }
        };
        return Ok(SectionApplied {
            content: bytes,
            mode,
            conflicted: false,
            clean_merge: false,
            conflict_sides: None,
        });
    }
    if !headers.has_hunks {
        // Pure rename/copy without content edits. Check transient peak live
        // memory BEFORE materializing an owned copy of a borrowed prior result.
        budget
            .check_live_fits(base.len(), "prepared patch output")
            .map_err(SectionApplyError::Invalid)?;
        return Ok(SectionApplied {
            content: base.into_owned(),
            mode,
            conflicted: false,
            clean_merge: false,
            conflict_sides: None,
        });
    }
    let base_text = std::str::from_utf8(base.as_ref()).map_err(|_| {
        SectionApplyError::DoesNotApply(format!(
            "cannot apply a text patch to binary content in '{target}'"
        ))
    })?;
    let section = normalize_section_quoted_prefixes(section).map_err(SectionApplyError::Invalid)?;
    let diffy_section = normalize_section_header_crlf_for_diffy(section.as_ref());
    let patch = diffy::Patch::from_str(diffy_section.as_ref())
        .map_err(|error| SectionApplyError::Invalid(format!("malformed patch: {error}")))?;
    let expected_output = patch_output_expected_bound(base_text.len(), &patch)
        .ok_or_else(|| SectionApplyError::Invalid(budget.limit_error("prepared patch output")))?;
    budget
        .check_live_fits(expected_output, "prepared patch output")
        .map_err(SectionApplyError::Invalid)?;
    let ws_rule = crate::command::diff::options::resolve_whitespace_rule_for_path(
        base_ws_rule,
        Path::new(target),
    );
    let fix_blank_at_eof =
        whitespace.fixes_whitespace() && !ws_rule.disabled && ws_rule.blank_at_eof;
    match apply_text_patch(base_text, &patch, context, fix_blank_at_eof) {
        Ok(result) => Ok(SectionApplied {
            content: result.into_bytes(),
            mode,
            conflicted: false,
            clean_merge: false,
            conflict_sides: None,
        }),
        Err(()) => {
            // PD-09 ③: three-way fallback — merge ours (current content)
            // against the patch applied to the RECORDED base blob. Only a
            // locally resolvable `index` old id enables it; anything
            // missing keeps the plain does-not-apply refusal.
            let base_bytes = match headers.index_old.as_deref() {
                Some(old_id) => resolver_mode
                    .resolve(old_id, budget)
                    .map_err(|err| match err {
                        PatchPreparationError::Invalid(msg) => SectionApplyError::Invalid(msg),
                        PatchPreparationError::DoesNotApply(msg) => {
                            SectionApplyError::DoesNotApply(msg)
                        }
                    })?,
                None => None,
            };
            let recorded_base = match base_bytes.and_then(|bytes| String::from_utf8(bytes).ok()) {
                Some(recorded_base) => recorded_base,
                None => {
                    return Err(SectionApplyError::DoesNotApply(format!(
                        "patch does not apply to '{target}'"
                    )));
                }
            };
            let theirs_bound = patch_output_expected_bound(recorded_base.len(), &patch)
                .ok_or_else(|| {
                    SectionApplyError::Invalid(budget.limit_error("three-way patch reconstruction"))
                })?;
            budget
                .check_live_fits(theirs_bound, "three-way patch reconstruction")
                .map_err(SectionApplyError::Invalid)?;
            let Ok(theirs) = apply_text_patch(&recorded_base, &patch, context, fix_blank_at_eof)
            else {
                return Err(SectionApplyError::DoesNotApply(format!(
                    "patch does not apply to '{target}'"
                )));
            };
            budget
                .charge_decoded(theirs.len() as u64, "three-way patch reconstruction")
                .map_err(SectionApplyError::Invalid)?;
            let merge_bound = base_text.len().max(theirs.len());
            budget
                .check_live_fits(merge_bound, "three-way merge output")
                .map_err(SectionApplyError::Invalid)?;
            match diffy::merge_bytes(
                recorded_base.as_bytes(),
                base_text.as_bytes(),
                theirs.as_bytes(),
            ) {
                Ok(merged) => Ok(SectionApplied {
                    content: merged,
                    mode,
                    conflicted: false,
                    clean_merge: true,
                    conflict_sides: None,
                }),
                Err(conflict) => {
                    if matches!(base, Cow::Borrowed(_)) {
                        budget
                            .check_live_fits(base.len(), "three-way conflict sides")
                            .map_err(SectionApplyError::Invalid)?;
                    }
                    Ok(SectionApplied {
                        content: conflict,
                        mode,
                        conflicted: true,
                        clean_merge: false,
                        conflict_sides: Some(ConflictSides {
                            base: recorded_base.into_bytes(),
                            ours: base.into_owned(),
                            theirs: theirs.into_bytes(),
                            base_mode: headers.old_mode.or(headers.index_mode),
                            theirs_mode: mode.or(headers.index_mode).or(headers.old_mode),
                        }),
                    })
                }
            }
        }
    }
}

/// Return every safe target named by a patch without reading the worktree,
/// applying post-strip `--directory` projection (ADR-AP-01 / AP-08).
/// Rename sections contribute BOTH sides (the source is deleted); copy
/// sections contribute the destination.
pub(crate) fn patch_targets_with_directory(
    patch_text: &str,
    strip: u32,
    directory: Option<&str>,
) -> Result<Vec<String>, String> {
    let normalized_dir = normalize_optional_directory(directory)?;
    let dir_ref = normalized_dir.as_deref();
    let workdir = util::try_working_dir().unwrap_or_else(|_| std::env::temp_dir());
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |target: String| {
        if seen.insert(target.clone()) {
            targets.push(target);
        }
    };
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let section = normalize_section_quoted_prefixes(&section)?;
        let section = section.as_ref();
        let headers = parse_section_headers_metadata(section, strip, &mut budget)?;
        if let (Some(from), Some(to)) = headers.rename_pair(dir_ref) {
            resolve_safe(&from, &workdir)?;
            resolve_safe(&to, &workdir)?;
            push(from);
            push(to);
            continue;
        }
        if let (Some(from), Some(to)) = headers.copy_pair(dir_ref) {
            resolve_safe(&from, &workdir)?;
            resolve_safe(&to, &workdir)?;
            push(to);
            continue;
        }
        if let Some((from, to)) = headers.cross_path_pair(section, strip, dir_ref)? {
            resolve_safe(&from, &workdir)?;
            resolve_safe(&to, &workdir)?;
            push(to);
            continue;
        }
        let target = headers.single_target(section, strip, dir_ref)?;
        resolve_safe(&target, &workdir)?;
        push(target);
    }
    Ok(targets)
}

/// Failure modes for [`read_regular_file_bounded`].
#[derive(Debug)]
pub(crate) enum BoundedFileReadError {
    Io(String),
    NotRegularFile(String),
    TooLarge,
}

/// Read a user-supplied patch or mbox file without blocking on FIFOs/devices or
/// allocating beyond `max_bytes`.
///
/// Opens with `O_NONBLOCK | O_CLOEXEC` (without `O_NOFOLLOW` so symlinks to
/// regular files remain supported), immediately `fstat`s the descriptor to
/// reject directories and non-regular special files (FIFOs, sockets, devices),
/// clears `O_NONBLOCK` on verified regular files, pre-checks `meta.len()`, and
/// bounds the streaming read to `max_bytes + 1` bytes.
pub(crate) fn read_regular_file_bounded(
    path: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedFileReadError> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;

        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(|err| BoundedFileReadError::Io(err.to_string()))?
    };

    #[cfg(not(unix))]
    let file = {
        let pre_meta =
            fs::metadata(path).map_err(|err| BoundedFileReadError::Io(err.to_string()))?;
        if pre_meta.is_dir() {
            return Err(BoundedFileReadError::NotRegularFile(
                "is a directory".to_string(),
            ));
        }
        if !pre_meta.is_file() {
            return Err(BoundedFileReadError::NotRegularFile(
                "not a regular file".to_string(),
            ));
        }
        fs::File::open(path).map_err(|err| BoundedFileReadError::Io(err.to_string()))?
    };

    let meta = file
        .metadata()
        .map_err(|err| BoundedFileReadError::Io(err.to_string()))?;
    if meta.is_dir() {
        return Err(BoundedFileReadError::NotRegularFile(
            "is a directory".to_string(),
        ));
    }
    if !meta.is_file() {
        return Err(BoundedFileReadError::NotRegularFile(
            "not a regular file".to_string(),
        ));
    }

    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        // SAFETY: `file` is a valid open regular-file descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
            // SAFETY: clearing `O_NONBLOCK` on a verified regular-file descriptor.
            let _ =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
        }
    }

    if meta.len() > max_bytes as u64 {
        return Err(BoundedFileReadError::TooLarge);
    }

    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| BoundedFileReadError::Io(err.to_string()))?;
    if bytes.len() > max_bytes {
        return Err(BoundedFileReadError::TooLarge);
    }
    Ok(bytes)
}

/// One named patch input source (either a CLI filename or `<stdin>`).
struct NamedPatchInput {
    source: String,
    text: String,
}

/// Read patches from the given files (retaining each CLI path verbatim, or
/// `<stdin>` for stdin/`-`), enforcing non-blocking regular-file checks and
/// the shared cumulative size cap (SAA-09).
fn read_patches(patches: &[String]) -> Result<Vec<NamedPatchInput>, String> {
    let mut inputs = Vec::new();
    let mut total_bytes = 0usize;
    let read_stdin_bounded = |remaining: usize| -> Result<Vec<u8>, String> {
        let mut buffer = Vec::new();
        io::stdin()
            .take(remaining as u64 + 1)
            .read_to_end(&mut buffer)
            .map_err(|err| format!("failed to read patch from stdin: {err}"))?;
        if buffer.len() > remaining {
            return Err(format!(
                "patch exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ));
        }
        Ok(buffer)
    };
    if patches.is_empty() {
        let buffer = read_stdin_bounded(MAX_PATCH_BYTES)?;
        let text = String::from_utf8(buffer).map_err(|_| "patch is not valid UTF-8".to_string())?;
        inputs.push(NamedPatchInput {
            source: "<stdin>".to_string(),
            text,
        });
    } else {
        for path in patches {
            let remaining = MAX_PATCH_BYTES.saturating_sub(total_bytes);
            let (source, bytes) = if path == "-" {
                ("<stdin>".to_string(), read_stdin_bounded(remaining)?)
            } else {
                let bytes =
                    read_regular_file_bounded(path, remaining).map_err(|err| match err {
                        BoundedFileReadError::Io(detail)
                        | BoundedFileReadError::NotRegularFile(detail) => {
                            format!("cannot read patch '{path}': {detail}")
                        }
                        BoundedFileReadError::TooLarge => format!(
                            "patch exceeds the {} MiB limit",
                            MAX_PATCH_BYTES / (1024 * 1024)
                        ),
                    })?;
                (path.clone(), bytes)
            };
            total_bytes = total_bytes.saturating_add(bytes.len());
            if total_bytes > MAX_PATCH_BYTES {
                return Err(format!(
                    "patch exceeds the {} MiB limit",
                    MAX_PATCH_BYTES / (1024 * 1024)
                ));
            }
            let text =
                String::from_utf8(bytes).map_err(|_| "patch is not valid UTF-8".to_string())?;
            inputs.push(NamedPatchInput { source, text });
        }
    }
    Ok(inputs)
}

/// PD-09 ②: parsed git extended headers of one file section.
#[derive(Debug, Default)]
pub(crate) struct SectionHeaders {
    /// Whether the section began with a `diff --git` header (as opposed to a
    /// traditional `---`/`+++` unified diff).
    is_git_diff: bool,
    /// `diff --git a/<old> b/<new>` sides, already `-p`-stripped.
    git_old: Option<String>,
    git_new: Option<String>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    new_file_mode: Option<u32>,
    deleted_file_mode: Option<u32>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    copy_from: Option<String>,
    copy_to: Option<String>,
    /// Parsed `similarity index <N>%` value (0..=100) for rename/copy summaries.
    similarity_index: Option<u8>,
    /// True whenever the section carries a `GIT binary patch` header, even
    /// when parsed in metadata-only mode without inflating the payload.
    has_binary: bool,
    binary: Option<BinaryHunk>,
    /// `index <old>..<new>[ <mode>]` blob ids (possibly abbreviated) —
    /// the three-way fallback's base/theirs anchors (PD-09 ③).
    index_old: Option<String>,
    /// The `index` line's post-image id.
    index_new: Option<String>,
    /// Optional trailing mode from an `index <old>..<new> <mode>` line.
    index_mode: Option<u32>,
    /// A content-less `Binary files … differ` marker.
    binary_marker: bool,
    /// Verified SVN-style empty deletion (`@@ +1 0,0 @@` with empty body),
    /// projected directly to a deletion target without forging a `diffy` hunk.
    svn_empty_delete_target: Option<String>,
    /// The section carries `--- `/`+++ ` unified content hunks.
    has_hunks: bool,
}

impl SectionHeaders {
    fn rename_pair(&self, directory: Option<&str>) -> (Option<String>, Option<String>) {
        (
            self.rename_from
                .clone()
                .map(|path| project_target(path, directory)),
            self.rename_to
                .clone()
                .map(|path| project_target(path, directory)),
        )
    }

    fn copy_pair(&self, directory: Option<&str>) -> (Option<String>, Option<String>) {
        (
            self.copy_from
                .clone()
                .map(|path| project_target(path, directory)),
            self.copy_to
                .clone()
                .map(|path| project_target(path, directory)),
        )
    }

    /// For a git-style patch with differing non-`/dev/null` old and new paths
    /// and no explicit `rename from`/`copy from` headers (e.g. a `diff --no-index`
    /// two-file patch `diff --git a/pre b/post`), return `(source, dest)` after
    /// `-p<strip>` stripping and optional `--directory` projection (`DFP-22`).
    fn cross_path_pair(
        &self,
        section: &str,
        strip: u32,
        directory: Option<&str>,
    ) -> Result<Option<(String, String)>, String> {
        if !self.is_git_diff
            || self.rename_from.is_some()
            || self.copy_from.is_some()
            || self.new_file_mode.is_some()
            || self.deleted_file_mode.is_some()
            || self.svn_empty_delete_target.is_some()
        {
            return Ok(None);
        }
        let (old_path, new_path) = if self.has_hunks {
            let normalized = normalize_section_header_crlf_for_diffy(section);
            let patch = diffy::Patch::from_str(normalized.as_ref())
                .map_err(|error| format!("malformed patch: {error}"))?;
            let (old_raw, new_raw) = (patch.original(), patch.modified());
            if old_raw == Some("/dev/null") || new_raw == Some("/dev/null") {
                return Ok(None);
            }
            let Some(old_raw) = old_raw else {
                return Ok(None);
            };
            let Some(new_raw) = new_raw else {
                return Ok(None);
            };
            let old_stripped = strip_validated_raw_path(old_raw, strip)?.ok_or_else(|| {
                format!("cannot strip {strip} path component(s) from '{old_raw}'")
            })?;
            let new_stripped = strip_validated_raw_path(new_raw, strip)?.ok_or_else(|| {
                format!("cannot strip {strip} path component(s) from '{new_raw}'")
            })?;
            (old_stripped, new_stripped)
        } else if let (Some(old), Some(new)) = (&self.git_old, &self.git_new) {
            (old.clone(), new.clone())
        } else {
            return Ok(None);
        };
        if old_path == new_path {
            return Ok(None);
        }
        Ok(Some((
            project_target(old_path, directory),
            project_target(new_path, directory),
        )))
    }

    fn display_target(&self, directory: Option<&str>) -> Option<String> {
        self.svn_empty_delete_target
            .clone()
            .or_else(|| self.git_new.clone())
            .or_else(|| self.git_old.clone())
            .or_else(|| self.rename_to.clone())
            .or_else(|| self.copy_to.clone())
            .map(|path| project_target(path, directory))
    }

    fn is_new_file(&self, section: &str) -> bool {
        if self.new_file_mode.is_some() {
            return true;
        }
        let normalized = normalize_section_header_crlf_for_diffy(section);
        diffy::Patch::from_str(normalized.as_ref())
            .ok()
            .is_some_and(|patch| patch.original() == Some("/dev/null"))
    }

    fn is_deletion(&self, section: &str) -> bool {
        if self.deleted_file_mode.is_some() || self.svn_empty_delete_target.is_some() {
            return true;
        }
        let normalized = normalize_section_header_crlf_for_diffy(section);
        diffy::Patch::from_str(normalized.as_ref())
            .ok()
            .is_some_and(|patch| patch.modified() == Some("/dev/null"))
    }

    /// Resolve a non-rename/copy section's single target path, stripping
    /// `strip` leading components first and then projecting under normalized
    /// `directory` (ADR-AP-01).
    fn single_target(
        &self,
        section: &str,
        strip: u32,
        directory: Option<&str>,
    ) -> Result<String, String> {
        let stripped = if let Some(target) = &self.svn_empty_delete_target {
            target.clone()
        } else if self.has_hunks {
            let normalized = normalize_section_header_crlf_for_diffy(section);
            let patch = diffy::Patch::from_str(normalized.as_ref())
                .map_err(|error| format!("malformed patch: {error}"))?;
            patch_target(&patch, strip, self.is_git_diff)?
        } else if self.deleted_file_mode.is_some() {
            self.git_old
                .clone()
                .ok_or_else(|| "patch section is missing its old filename".to_string())?
        } else {
            self.git_new
                .clone()
                .or_else(|| self.git_old.clone())
                .ok_or_else(|| "patch section is missing a target filename".to_string())?
        };
        Ok(project_target(stripped, directory))
    }
}

enum SvnEmptyDeleteParse {
    NotSvnEmptyDelete,
    Verified { target: String },
    Malformed(String),
}

fn is_svn_empty_delete_hunk_header(line: &str) -> bool {
    let trimmed = line.trim_end_matches('\r');
    trimmed == "@@ +1 0,0 @@" || trimmed.starts_with("@@ +1 0,0 @@ ")
}

fn parse_unified_header_path_and_meta<'a>(
    line: &'a str,
    prefix: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    let rest = line.strip_prefix(prefix)?.trim_end_matches('\r');
    match rest.split_once('\t') {
        Some((path, meta)) => Some((path, Some(meta.trim()))),
        None => Some((rest, None)),
    }
}

/// Inspect the hunk portion of a section (starting at the first `--- ` or `@@ `
/// line) for an SVN-style empty deletion (`@@ +1 0,0 @@`).
///
/// Verified empty deletions are projected into deletion metadata without
/// forging a synthetic `diffy` hunk; malformed `@@ +1 0,0 @@` sections (e.g.,
/// carrying non-empty body lines or lacking a deletion header) are rejected
/// fail-closed.
fn detect_svn_empty_delete(
    tail_lines: &[&str],
    headers: &SectionHeaders,
    strip: u32,
) -> SvnEmptyDeleteParse {
    let mut old_header: Option<(&str, Option<&str>)> = None;
    let mut new_header: Option<(&str, Option<&str>)> = None;
    let mut first_hunk_idx: Option<usize> = None;

    for (idx, line) in tail_lines.iter().enumerate() {
        if line.starts_with("@@ ") {
            first_hunk_idx = Some(idx);
            break;
        }
        if old_header.is_none()
            && let Some(parsed) = parse_unified_header_path_and_meta(line, "--- ")
        {
            old_header = Some(parsed);
        } else if new_header.is_none()
            && let Some(parsed) = parse_unified_header_path_and_meta(line, "+++ ")
        {
            new_header = Some(parsed);
        }
    }

    let Some(hunk_idx) = first_hunk_idx else {
        return SvnEmptyDeleteParse::NotSvnEmptyDelete;
    };

    if !is_svn_empty_delete_hunk_header(tail_lines[hunk_idx]) {
        if tail_lines[hunk_idx + 1..]
            .iter()
            .any(|line| is_svn_empty_delete_hunk_header(line))
        {
            return SvnEmptyDeleteParse::Malformed(
                "malformed patch: unexpected SVN empty deletion '@@ +1 0,0 @@' after another hunk"
                    .to_string(),
            );
        }
        return SvnEmptyDeleteParse::NotSvnEmptyDelete;
    }

    let is_delete_header = headers.deleted_file_mode.is_some()
        || new_header
            .is_some_and(|(path, meta)| path == "/dev/null" || meta == Some("(nonexistent)"));
    if !is_delete_header {
        return SvnEmptyDeleteParse::Malformed(
            "malformed patch: SVN empty deletion '@@ +1 0,0 @@' requires a deletion header"
                .to_string(),
        );
    }

    for body_line in &tail_lines[hunk_idx + 1..] {
        if !body_line.trim_end_matches('\r').is_empty() {
            return SvnEmptyDeleteParse::Malformed(
                "malformed patch: SVN empty deletion '@@ +1 0,0 @@' cannot carry non-empty body lines"
                    .to_string(),
            );
        }
    }

    if let Some((old_raw, _)) = old_header
        && old_raw == "/dev/null"
    {
        return SvnEmptyDeleteParse::Malformed(
            "malformed patch: SVN empty deletion '@@ +1 0,0 @@' cannot delete '/dev/null'"
                .to_string(),
        );
    }

    let target = if let Some(git_old) = &headers.git_old {
        git_old.clone()
    } else if let Some((old_raw, _)) = old_header {
        match strip_validated_raw_path(old_raw, strip) {
            Ok(Some(stripped)) => stripped,
            Ok(None) => {
                return SvnEmptyDeleteParse::Malformed(format!(
                    "malformed patch: cannot strip {strip} path components from '{old_raw}'"
                ));
            }
            Err(err) => return SvnEmptyDeleteParse::Malformed(err),
        }
    } else {
        return SvnEmptyDeleteParse::Malformed(
            "malformed patch: SVN empty deletion '@@ +1 0,0 @@' is missing a source path"
                .to_string(),
        );
    };

    SvnEmptyDeleteParse::Verified { target }
}

/// A decoded `GIT binary patch` forward hunk (inflated payload).
#[derive(Debug)]
enum BinaryHunk {
    Literal { size: u64, data: Vec<u8> },
    Delta { size: u64, data: Vec<u8> },
}

/// Parse one file section's git extended headers (`strip` applied to
/// every path) while enforcing the cumulative decoded-data budget on binary
/// hunks.
fn parse_section_headers_with_budget(
    section: &str,
    strip: u32,
    budget: &mut PatchMemoryBudget,
) -> Result<SectionHeaders, String> {
    parse_section_headers_inner(section, strip, budget, true, None)
}

/// Parse one file section's metadata headers without inflating binary payloads,
/// while still validating binary hunk headers and enforcing the cumulative
/// declared-size budget.
fn parse_section_headers_metadata(
    section: &str,
    strip: u32,
    budget: &mut PatchMemoryBudget,
) -> Result<SectionHeaders, String> {
    parse_section_headers_inner(section, strip, budget, false, None)
}

/// Parse one file section's git extended headers (`strip` applied to
/// every path). `rename from`/`copy from` lines carry NO `a/`/`b/`
/// prefix, so — like `git apply` — one fewer component is stripped from
/// them.
fn parse_section_headers_inner(
    section: &str,
    strip: u32,
    budget: &mut PatchMemoryBudget,
    decode_binary: bool,
    loc: Option<PatchSourceLoc<'_>>,
) -> Result<SectionHeaders, String> {
    let mut headers = SectionHeaders::default();
    let bare_strip = strip.saturating_sub(1);
    let all_lines: Vec<&str> = section
        .split_inclusive('\n')
        .map(|raw| split_line_eol(raw).0)
        .collect();
    let mut idx = 0usize;
    while idx < all_lines.len() {
        let line = all_lines[idx];
        if line.starts_with("--- ") || line.starts_with("@@ ") {
            match detect_svn_empty_delete(&all_lines[idx..], &headers, strip) {
                SvnEmptyDeleteParse::NotSvnEmptyDelete => {
                    headers.has_hunks = true;
                }
                SvnEmptyDeleteParse::Verified { target } => {
                    headers.svn_empty_delete_target = Some(target);
                    headers.has_hunks = false;
                }
                SvnEmptyDeleteParse::Malformed(err) => return Err(err),
            }
            break;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            headers.is_git_diff = true;
            let (old, new) = parse_diff_git_sides(rest, strip)?;
            headers.git_old = old;
            headers.git_new = new;
        } else if let Some(rest) = line.strip_prefix("old mode ") {
            headers.old_mode = Some(parse_git_mode(rest)?);
        } else if let Some(rest) = line.strip_prefix("new mode ") {
            headers.new_mode = Some(parse_git_mode(rest)?);
        } else if let Some(rest) = line.strip_prefix("new file mode ") {
            headers.new_file_mode = Some(parse_git_mode(rest)?);
        } else if let Some(rest) = line.strip_prefix("deleted file mode ") {
            headers.deleted_file_mode = Some(parse_git_mode(rest)?);
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            headers.rename_from = Some(strip_bare_header_path(rest, bare_strip)?);
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            headers.rename_to = Some(strip_bare_header_path(rest, bare_strip)?);
        } else if let Some(rest) = line.strip_prefix("copy from ") {
            headers.copy_from = Some(strip_bare_header_path(rest, bare_strip)?);
        } else if let Some(rest) = line.strip_prefix("copy to ") {
            headers.copy_to = Some(strip_bare_header_path(rest, bare_strip)?);
        } else if let Some(rest) = line.strip_prefix("similarity index ") {
            if let Some(pct_str) = rest.trim().strip_suffix('%')
                && let Ok(pct) = pct_str.trim().parse::<u8>()
                && pct <= 100
            {
                headers.similarity_index = Some(pct);
            }
        } else if line == "GIT binary patch" {
            headers.has_binary = true;
            headers.binary = parse_binary_hunk(&all_lines, idx, budget, decode_binary, loc)?;
            break;
        } else if line.starts_with("Binary files ") && line.ends_with(" differ") {
            headers.binary_marker = true;
        } else if let Some(rest) = line.strip_prefix("index ")
            && let Some((old_id, _)) = rest
                .split_whitespace()
                .next()
                .and_then(|ids| ids.split_once(".."))
            && !old_id.is_empty()
            && old_id.bytes().all(|b| b.is_ascii_hexdigit())
            && !old_id.bytes().all(|b| b == b'0')
        {
            headers.index_old = Some(old_id.to_string());
            if let Some((_, new_id)) = rest
                .split_whitespace()
                .next()
                .and_then(|ids| ids.split_once(".."))
                && !new_id.is_empty()
                && new_id.bytes().all(|b| b.is_ascii_hexdigit())
            {
                headers.index_new = Some(new_id.to_string());
            }
            if let Some(mode_str) = rest.split_whitespace().nth(1)
                && let Ok(parsed_mode) = parse_git_mode(mode_str)
            {
                headers.index_mode = Some(parsed_mode);
            }
        }
        // `index`, `dissimilarity index`, mail noise — ignored.
        idx += 1;
    }
    if headers.rename_from.is_some() != headers.rename_to.is_some() {
        return Err("rename patch is missing one of its 'rename from'/'rename to' lines".into());
    }
    if headers.copy_from.is_some() != headers.copy_to.is_some() {
        return Err("copy patch is missing one of its 'copy from'/'copy to' lines".into());
    }
    if headers.new_file_mode.is_some() {
        let target = if headers.rename_from.is_some() {
            headers.rename_to.as_deref()
        } else if headers.copy_from.is_some() {
            headers.copy_to.as_deref()
        } else {
            None
        };
        if let Some(target) = target {
            return Err(format!("new file {target} depends on old contents"));
        }
    }
    Ok(headers)
}

/// Split `a/<old> b/<new>` from a `diff --git ` line, including Git C-style
/// quoted paths that were preserved in quoted form (e.g. paths containing `\"`,
/// `\t`, or `" b/"`).
fn parse_diff_git_sides(
    rest: &str,
    strip: u32,
) -> Result<(Option<String>, Option<String>), String> {
    if rest.starts_with('"') || rest.contains(" \"") {
        let (left, right) = unquote_diff_git_header_sides(rest)?;
        let old = Some(strip_header_path(&left, strip)?);
        let new = Some(strip_header_path(&right, strip)?);
        return Ok((old, new));
    }
    if let Some((left, right)) = rest.split_once(" b/") {
        if strip == 0 {
            // git -p0 uses the header names verbatim (`a/x`, `b/x`), matching
            // how the same run's `---`/`+++` hunk names resolve.
            let old = Some(strip_header_path(left, 0)?);
            let new = Some(strip_header_path(&format!("b/{right}"), 0)?);
            return Ok((old, new));
        }
        let old = left.strip_prefix("a/").map(str::to_string);
        let old = match old {
            Some(path) => Some(strip_header_path(&path, strip - 1)?),
            None => None,
        };
        let new = Some(strip_header_path(right, strip - 1)?);
        return Ok((old, new));
    }

    // Handle `--no-prefix` (or custom-prefix) `diff --git <path> <path>` headers.
    let mid = rest.len() / 2;
    if rest.len() % 2 == 1
        && rest.as_bytes().get(mid) == Some(&b' ')
        && rest[..mid] == rest[mid + 1..]
    {
        let side = &rest[..mid];
        let stripped = strip_header_path(side, strip)?;
        return Ok((Some(stripped.clone()), Some(stripped)));
    }
    let mut parts = rest.split(' ');
    if let (Some(left), Some(right), None) = (parts.next(), parts.next(), parts.next())
        && !left.is_empty()
        && !right.is_empty()
    {
        let old = Some(strip_header_path(left, strip)?);
        let new = Some(strip_header_path(right, strip)?);
        return Ok((old, new));
    }
    Ok((None, None))
}

/// Strip components from an already-deprefixed header path.
fn strip_header_path(path: &str, remaining_strip: u32) -> Result<String, String> {
    if is_absolute_or_rooted_patch_path(path) || path.contains('\0') {
        return Err(format!("refusing absolute or NUL patch path '{path}'"));
    }
    if remaining_strip == 0 {
        return Ok(path.to_string());
    }
    strip_path(path, remaining_strip)
        .ok_or_else(|| format!("cannot strip {remaining_strip} path component(s) from '{path}'"))
}

/// Strip a bare (`rename from`-style, unprefixed) header path.
fn strip_bare_header_path(path: &str, bare_strip: u32) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.starts_with('"') {
        let decoded = unquote_header_path(trimmed)?;
        strip_header_path(&decoded, bare_strip)
    } else {
        strip_header_path(trimmed, bare_strip)
    }
}

fn parse_git_mode(rest: &str) -> Result<u32, String> {
    let mode = u32::from_str_radix(rest.trim(), 8)
        .map_err(|_| format!("invalid git file mode '{}'", rest.trim()))?;
    match mode & 0o170000 {
        0o100000 | 0o120000 | 0o160000 => Ok(mode),
        _ => Err(format!("unsupported git file mode '{}'", rest.trim())),
    }
}

/// Decode one binary hunk starting at `marker_idx` (tracking exact 0-based
/// line indices within the section for `<file>:<line>` diagnostics). Returns
/// `(decoded_hunk, next_line_idx)`.
fn parse_single_binary_hunk(
    all_lines: &[&str],
    header_idx: usize,
    marker_idx: usize,
    budget: &mut PatchMemoryBudget,
    decode_payload: bool,
    loc: Option<PatchSourceLoc<'_>>,
) -> Result<(Option<BinaryHunk>, usize), String> {
    let Some(&marker) = all_lines.get(marker_idx) else {
        return Err(match loc {
            Some(loc) => loc.unrecognized_binary_patch(header_idx),
            None => "binary patch is missing its literal/delta marker".to_string(),
        });
    };
    let Some((kind, size_str)) = marker.split_once(' ') else {
        return Err(match loc {
            Some(loc) => loc.unrecognized_binary_patch(header_idx),
            None => format!("malformed binary patch marker '{marker}'"),
        });
    };
    if !matches!(kind, "literal" | "delta") {
        return Err(match loc {
            Some(loc) => loc.unrecognized_binary_patch(header_idx),
            None => format!("unsupported binary patch kind '{kind}'"),
        });
    }
    let size: u64 = size_str.trim().parse().map_err(|_| match loc {
        Some(loc) => loc.corrupt_binary_patch(marker_idx, marker),
        None => format!("malformed binary patch size in '{marker}'"),
    })?;
    if size > MAX_PATCH_BYTES as u64 {
        return Err(format!(
            "binary patch payload exceeds the {} MiB limit",
            MAX_PATCH_BYTES / (1024 * 1024)
        ));
    }
    budget.check_decoded_fits(size, "cumulative binary patch payload")?;
    if !decode_payload {
        budget.charge_decoded(size, "cumulative binary patch payload")?;
        return Ok((None, marker_idx + 1));
    }
    let mut deflated: Vec<u8> = Vec::new();
    let mut idx = marker_idx + 1;
    let mut end_idx = idx;
    let mut end_line = "";
    while idx < all_lines.len() {
        let line = all_lines[idx];
        if line.is_empty() {
            end_idx = idx;
            end_line = line;
            idx += 1;
            break;
        }
        decode_base85_line(line, &mut deflated).map_err(|detail| match loc {
            Some(loc) => loc.corrupt_binary_patch(idx, line),
            None => detail,
        })?;
        end_idx = idx;
        end_line = line;
        idx += 1;
    }
    let remaining = budget.remaining_decoded();
    let data = inflate_bounded(&deflated, size, remaining, budget.limit).map_err(|detail| {
        if detail.contains("exceeds the") {
            detail
        } else {
            match loc {
                Some(loc) => loc.corrupt_binary_patch(end_idx, end_line),
                None => detail,
            }
        }
    })?;
    budget.charge_decoded(data.len() as u64, "cumulative binary patch payload")?;
    let hunk = match kind {
        "literal" => BinaryHunk::Literal { size, data },
        "delta" => BinaryHunk::Delta { size, data },
        other => return Err(format!("unsupported binary patch kind '{other}'")),
    };
    Ok((Some(hunk), idx))
}

/// Decode the FORWARD hunk after a `GIT binary patch` line: a
/// `literal <n>` / `delta <n>` marker followed by base85 lines up to a
/// blank line. When `loc` is provided (`libra apply`), any trailing reverse
/// binary hunk is also validated for syntax/base85/zlib integrity.
///
/// Enforces the cumulative `budget` BEFORE decoding or inflating beyond the
/// remaining allowance. When `decode_payload` is `false`, validates the header
/// and charges the declared payload size against `budget` without inflating.
fn parse_binary_hunk(
    all_lines: &[&str],
    git_binary_idx: usize,
    budget: &mut PatchMemoryBudget,
    decode_payload: bool,
    loc: Option<PatchSourceLoc<'_>>,
) -> Result<Option<BinaryHunk>, String> {
    let (forward, next_idx) = parse_single_binary_hunk(
        all_lines,
        git_binary_idx,
        git_binary_idx + 1,
        budget,
        decode_payload,
        loc,
    )?;
    if decode_payload
        && loc.is_some()
        && let Some(&next_line) = all_lines.get(next_idx)
        && !next_line.is_empty()
        && next_line != "-- "
        && (next_line.starts_with("literal ") || next_line.starts_with("delta "))
    {
        let mut reverse_budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
        let _ = parse_single_binary_hunk(
            all_lines,
            git_binary_idx,
            next_idx,
            &mut reverse_budget,
            true,
            loc,
        )?;
    }
    Ok(forward)
}

/// Git's base85 alphabet (`base85.c`).
const BASE85_ALPHABET: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn base85_value(byte: u8) -> Option<u32> {
    BASE85_ALPHABET
        .iter()
        .position(|&candidate| candidate == byte)
        .map(|index| index as u32)
}

/// Decode one binary-patch line: a length prefix (`A`-`Z` = 1–26,
/// `a`-`z` = 27–52 bytes) followed by base85 groups of five characters
/// encoding four bytes each.
fn decode_base85_line(line: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let bytes = line.as_bytes();
    let Some(&len_char) = bytes.first() else {
        return Err("empty binary patch line".into());
    };
    let byte_len = match len_char {
        b'A'..=b'Z' => (len_char - b'A' + 1) as usize,
        b'a'..=b'z' => (len_char - b'a' + 27) as usize,
        _ => return Err(format!("malformed binary patch line length in '{line}'")),
    };
    let payload = &bytes[1..];
    if payload.len() != byte_len.div_ceil(4) * 5 {
        return Err(format!("malformed binary patch line '{line}'"));
    }
    let mut decoded: Vec<u8> = Vec::with_capacity(byte_len.div_ceil(4) * 4);
    for group in payload.chunks(5) {
        let mut acc: u32 = 0;
        for &ch in group {
            let value = base85_value(ch)
                .ok_or_else(|| format!("invalid base85 character '{}'", ch as char))?;
            acc = acc
                .checked_mul(85)
                .and_then(|acc| acc.checked_add(value))
                .ok_or_else(|| format!("base85 overflow in line '{line}'"))?;
        }
        decoded.extend_from_slice(&acc.to_be_bytes());
    }
    decoded.truncate(byte_len);
    out.extend_from_slice(&decoded);
    Ok(())
}

/// Inflate a zlib stream with a hard output bound capped by both the declared
/// payload size and `remaining_budget`, so hostile multi-hunk input cannot
/// balloon memory across sections.
fn inflate_bounded(
    deflated: &[u8],
    expected: u64,
    remaining_budget: usize,
    budget_limit: usize,
) -> Result<Vec<u8>, String> {
    use flate2::read::ZlibDecoder;

    if expected > remaining_budget as u64 {
        return Err(format!(
            "cumulative binary patch payload exceeds the {} limit",
            format_budget_limit(budget_limit)
        ));
    }
    let cap = expected.min(remaining_budget as u64);
    let mut data = Vec::new();
    ZlibDecoder::new(deflated)
        .take(cap + 1)
        .read_to_end(&mut data)
        .map_err(|error| format!("binary patch payload does not inflate: {error}"))?;
    if data.len() as u64 > expected {
        return Err("binary patch payload is larger than declared".into());
    }
    if data.len() as u64 != expected {
        return Err("binary patch payload is smaller than declared".into());
    }
    if data.len() > remaining_budget {
        return Err(format!(
            "cumulative binary patch payload exceeds the {} limit",
            format_budget_limit(budget_limit)
        ));
    }
    Ok(data)
}

/// Apply a git pack-style delta to `base` (varint base/result sizes, then
/// copy/insert opcodes), enforcing the cumulative `budget` BEFORE allocating
/// the output buffer.
fn apply_git_delta(
    base: &[u8],
    delta: &[u8],
    budget: &mut PatchMemoryBudget,
) -> Result<Vec<u8>, DeltaApplyError> {
    fn varint(data: &[u8], pos: &mut usize) -> Result<u64, DeltaApplyError> {
        let mut value: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = *data.get(*pos).ok_or_else(|| {
                DeltaApplyError::DoesNotApply("truncated delta header".to_string())
            })?;
            *pos += 1;
            if shift == 63 {
                if (byte & 0x80) != 0 || (byte & 0x7f) > 1 {
                    return Err(DeltaApplyError::DoesNotApply(
                        "oversized delta header".into(),
                    ));
                }
            } else if shift > 63 {
                return Err(DeltaApplyError::DoesNotApply(
                    "oversized delta header".into(),
                ));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    let mut pos = 0usize;
    let base_size = varint(delta, &mut pos)?;
    if base_size != base.len() as u64 {
        return Err(DeltaApplyError::DoesNotApply(format!(
            "delta expects a {base_size}-byte base but the current content is {} bytes",
            base.len()
        )));
    }
    let result_size = varint(delta, &mut pos)?;
    if result_size > MAX_PATCH_BYTES as u64 {
        return Err(DeltaApplyError::BudgetExceeded(format!(
            "delta result exceeds the {} MiB limit",
            MAX_PATCH_BYTES / (1024 * 1024)
        )));
    }
    budget
        .check_decoded_fits(result_size, "cumulative delta reconstruction output")
        .map_err(DeltaApplyError::BudgetExceeded)?;
    let result_size_usize = usize::try_from(result_size).map_err(|_| {
        DeltaApplyError::BudgetExceeded(
            budget.limit_error("cumulative delta reconstruction output"),
        )
    })?;
    let mut result: Vec<u8> = Vec::with_capacity(result_size_usize);
    while pos < delta.len() {
        let opcode = delta[pos];
        pos += 1;
        if opcode & 0x80 != 0 {
            // Copy from base: optional offset/size bytes selected by bits.
            let mut offset: u64 = 0;
            for bit in 0..4 {
                if opcode & (1 << bit) != 0 {
                    let byte = *delta.get(pos).ok_or_else(|| {
                        DeltaApplyError::DoesNotApply("truncated delta copy op".to_string())
                    })?;
                    pos += 1;
                    offset |= u64::from(byte) << (8 * bit);
                }
            }
            let mut size: u64 = 0;
            for bit in 0..3 {
                if opcode & (0x10 << bit) != 0 {
                    let byte = *delta.get(pos).ok_or_else(|| {
                        DeltaApplyError::DoesNotApply("truncated delta copy op".to_string())
                    })?;
                    pos += 1;
                    size |= u64::from(byte) << (8 * bit);
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let start = usize::try_from(offset)
                .map_err(|_| DeltaApplyError::DoesNotApply("delta copy overflow".to_string()))?;
            let len = usize::try_from(size)
                .map_err(|_| DeltaApplyError::DoesNotApply("delta copy overflow".to_string()))?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| DeltaApplyError::DoesNotApply("delta copy overflow".to_string()))?;
            let slice = base.get(start..end).ok_or_else(|| {
                DeltaApplyError::DoesNotApply("delta copy reads outside the base".to_string())
            })?;
            result.extend_from_slice(slice);
        } else if opcode != 0 {
            let len = opcode as usize;
            let slice = delta.get(pos..pos + len).ok_or_else(|| {
                DeltaApplyError::DoesNotApply("truncated delta insert op".to_string())
            })?;
            pos += len;
            result.extend_from_slice(slice);
        } else {
            return Err(DeltaApplyError::DoesNotApply(
                "delta opcode 0 is reserved".into(),
            ));
        }
        if result.len() as u64 > result_size {
            return Err(DeltaApplyError::DoesNotApply(
                "delta result is larger than declared".into(),
            ));
        }
    }
    if result.len() as u64 != result_size {
        return Err(DeltaApplyError::DoesNotApply(
            "delta result is smaller than declared".into(),
        ));
    }
    budget
        .charge_decoded(
            result.len() as u64,
            "cumulative delta reconstruction output",
        )
        .map_err(DeltaApplyError::BudgetExceeded)?;
    Ok(result)
}

/// PD-09 ③: every `index` header old-blob id named by the patch, for
/// callers that pre-resolve bases through the FULL object store
/// (packs included) before invoking [`prepare_patch_opts`].
pub(crate) fn patch_index_old_ids(patch_text: &str, strip: u32) -> Vec<String> {
    let mut ids = Vec::new();
    let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
    for section in split_file_patches(patch_text) {
        let Ok(section) = normalize_section_quoted_prefixes(&section) else {
            continue;
        };
        if let Ok(headers) = parse_section_headers_metadata(section.as_ref(), strip, &mut budget)
            && let Some(old_id) = headers.index_old
            && !ids.contains(&old_id)
        {
            ids.push(old_id);
        }
    }
    ids
}

/// Maximum delta-chain depth tolerated during pack preflight before failing
/// closed (matches Git/Libra safety limits against pathological chains).
const MAX_PACK_DELTA_CHAIN_DEPTH: usize = 512;

/// Maximum inflated bytes read while inspecting a loose header or delta
/// base/target varint pair during preflight (never decompresses full payloads).
const PREFLIGHT_HEADER_INFLATE_LIMIT: u64 = 64 * 1024;

struct PreflightInflateLimit<R> {
    inner: R,
    consumed: u64,
}

impl<R> PreflightInflateLimit<R> {
    fn new(inner: R) -> Self {
        Self { inner, consumed: 0 }
    }
}

impl<R: Read> Read for PreflightInflateLimit<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = PREFLIGHT_HEADER_INFLATE_LIMIT.saturating_sub(self.consumed);
        if remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header inflation exceeded limit",
            ));
        }
        let max_len = buf.len().min(remaining as usize);
        let n = self.inner.read(&mut buf[..max_len])?;
        self.consumed = self.consumed.saturating_add(n as u64);
        Ok(n)
    }
}

fn local_object_dirs(storage: &Path) -> Vec<PathBuf> {
    let primary = storage.join("objects");
    let mut dirs = vec![primary.clone()];
    dirs.extend(crate::internal::alternates::resolve_chain(&primary));
    dirs
}

fn read_be_u32(reader: &mut impl Read) -> io::Result<u32> {
    let mut bytes = [0u8; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_be_bytes(bytes))
}

fn read_be_u64(reader: &mut impl Read) -> io::Result<u64> {
    let mut bytes = [0u8; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_be_bytes(bytes))
}

fn read_single_byte(reader: &mut impl Read) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    Ok(byte[0])
}

struct PackIdxHeader {
    version2: bool,
    fanout: [u32; 256],
    hash_len: usize,
}

impl PackIdxHeader {
    fn read(file: &mut fs::File) -> io::Result<Option<Self>> {
        use std::io::{Seek, SeekFrom};

        let mut magic = [0u8; 4];
        file.read_exact(&mut magic)?;
        let version2 = magic == [0xff, 0x74, 0x4f, 0x63];
        if version2 {
            let version = read_be_u32(file)?;
            if version != 2 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported pack index version {version}"),
                ));
            }
        } else {
            file.seek(SeekFrom::Start(0))?;
        }
        let hash_len = git_internal::hash::get_hash_kind().size();
        if !version2 && hash_len != 20 {
            return Ok(None);
        }
        let mut fanout = [0u32; 256];
        let mut prev = 0u32;
        for slot in &mut fanout {
            let value = read_be_u32(file)?;
            if value < prev {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "corrupt pack index fanout table",
                ));
            }
            prev = value;
            *slot = value;
        }
        let count = u64::from(fanout[255]);
        let min_len = if version2 {
            let entry_bytes = (hash_len as u64).checked_add(8).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "pack index entry size overflow")
            })?;
            let table_bytes = count.checked_mul(entry_bytes).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "pack index table size overflow")
            })?;
            (8u64 + 256 * 4)
                .checked_add(table_bytes)
                .and_then(|v| v.checked_add(2 * hash_len as u64))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "pack index size overflow")
                })?
        } else {
            let table_bytes = count.checked_mul(24).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "pack index table size overflow")
            })?;
            (256u64 * 4)
                .checked_add(table_bytes)
                .and_then(|v| v.checked_add(40))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "pack index size overflow")
                })?
        };
        if file.metadata()?.len() < min_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated pack index file",
            ));
        }
        Ok(Some(Self {
            version2,
            fanout,
            hash_len,
        }))
    }

    fn bucket(&self, first_byte: u8) -> (u64, u64) {
        let idx = first_byte as usize;
        let start = if idx == 0 {
            0
        } else {
            u64::from(self.fanout[idx - 1])
        };
        let end = u64::from(self.fanout[idx]);
        (start, end)
    }

    fn object_count(&self) -> u64 {
        u64::from(self.fanout[255])
    }

    fn names_offset(&self) -> u64 {
        if self.version2 { 8 + 256 * 4 } else { 256 * 4 }
    }
}

fn list_pack_indexes(objects_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let pack_dir = objects_dir.join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut indexes = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "idx") {
            let metadata = fs::metadata(&path)?;
            if metadata.is_file() {
                indexes.push(path);
            }
        }
    }
    indexes.sort();
    Ok(indexes)
}

fn lookup_pack_offset_in_idx(
    idx_path: &Path,
    oid: &git_internal::hash::ObjectHash,
) -> Result<Option<u64>, BoundedBlobError> {
    use std::{
        cmp::Ordering,
        io::{Seek, SeekFrom},
    };

    let mut file = fs::File::open(idx_path)
        .map_err(|error| BoundedBlobError::Other(format!("cannot open pack index: {error}")))?;
    let Some(header) = PackIdxHeader::read(&mut file)
        .map_err(|error| BoundedBlobError::Other(format!("invalid pack index: {error}")))?
    else {
        return Ok(None);
    };
    let target = oid.as_ref();
    if target.len() != header.hash_len {
        return Ok(None);
    }
    let (mut low, mut high) = header.bucket(target[0]);
    let names_at = header.names_offset();
    let hash_len_u64 = header.hash_len as u64;
    let mut entry_hash = vec![0u8; header.hash_len];

    while low < high {
        let mid = low + (high - low) / 2;
        if header.version2 {
            file.seek(SeekFrom::Start(names_at + mid * hash_len_u64))
                .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
            file.read_exact(&mut entry_hash)
                .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
        } else {
            file.seek(SeekFrom::Start(names_at + mid * 24 + 4))
                .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
            file.read_exact(&mut entry_hash)
                .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
        }
        match entry_hash.as_slice().cmp(target) {
            Ordering::Less => low = mid + 1,
            Ordering::Greater => high = mid,
            Ordering::Equal => {
                let offset = if header.version2 {
                    let count = header.object_count();
                    let crc_at = names_at + count * hash_len_u64;
                    let offsets_at = crc_at + count * 4;
                    file.seek(SeekFrom::Start(offsets_at + mid * 4))
                        .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
                    let raw = read_be_u32(&mut file)
                        .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
                    if raw & 0x8000_0000 == 0 {
                        u64::from(raw)
                    } else {
                        let large_idx = u64::from(raw & 0x7fff_ffff);
                        let large_at = offsets_at + count * 4 + large_idx * 8;
                        file.seek(SeekFrom::Start(large_at))
                            .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
                        read_be_u64(&mut file)
                            .map_err(|error| BoundedBlobError::Other(error.to_string()))?
                    }
                } else {
                    file.seek(SeekFrom::Start(names_at + mid * 24))
                        .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
                    u64::from(
                        read_be_u32(&mut file)
                            .map_err(|error| BoundedBlobError::Other(error.to_string()))?,
                    )
                };
                return Ok(Some(offset));
            }
        }
    }
    Ok(None)
}

fn read_loose_declared_size(
    objects_dir: &Path,
    oid: &git_internal::hash::ObjectHash,
) -> Result<Option<u64>, BoundedBlobError> {
    let hex = oid.to_string();
    let path = objects_dir.join(&hex[..2]).join(&hex[2..]);
    if !path.is_file() {
        return Ok(None);
    }
    let file = fs::File::open(&path)
        .map_err(|error| BoundedBlobError::Other(format!("cannot open loose object: {error}")))?;
    let decoder = flate2::read::ZlibDecoder::new(file);
    let mut limited = PreflightInflateLimit::new(decoder);
    let mut header = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = limited.read(&mut byte).map_err(|error| {
            BoundedBlobError::Other(format!("invalid loose object header for {oid}: {error}"))
        })?;
        if n == 0 {
            return Err(BoundedBlobError::Other(format!(
                "loose object {oid} ended before header NUL"
            )));
        }
        if byte[0] == 0 {
            break;
        }
        header.push(byte[0]);
    }
    let header_str = std::str::from_utf8(&header)
        .map_err(|_| BoundedBlobError::Other(format!("loose object {oid} has non-UTF-8 header")))?;
    let size = header_str
        .split_once(' ')
        .and_then(|(_, size)| size.parse::<u64>().ok())
        .ok_or_else(|| {
            BoundedBlobError::Other(format!("loose object {oid} has malformed size header"))
        })?;
    Ok(Some(size))
}

fn read_pack_entry_type_and_size(reader: &mut impl Read) -> io::Result<(u8, u64)> {
    let mut current = read_single_byte(reader)?;
    let kind = (current >> 4) & 0x07;
    let mut size = u64::from(current & 0x0f);
    let mut shift = 4u32;
    while current & 0x80 != 0 {
        current = read_single_byte(reader)?;
        let part = u64::from(current & 0x7f);
        if shift >= 64 || part > (u64::MAX >> shift) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pack object size varint overflow",
            ));
        }
        size |= part << shift;
        shift += 7;
    }
    Ok((kind, size))
}

fn read_pack_ofs_distance(reader: &mut impl Read) -> io::Result<u64> {
    let mut current = read_single_byte(reader)?;
    let mut distance = u64::from(current & 0x7f);
    let mut count = 1usize;
    while current & 0x80 != 0 {
        if count >= 10 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "overlong OFS_DELTA base distance",
            ));
        }
        current = read_single_byte(reader)?;
        let next = distance.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "OFS_DELTA distance overflow")
        })?;
        if next > (u64::MAX >> 7) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "OFS_DELTA distance overflow",
            ));
        }
        distance = (next << 7)
            .checked_add(u64::from(current & 0x7f))
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "OFS_DELTA distance overflow")
            })?;
        count += 1;
    }
    Ok(distance)
}

fn read_stream_delta_varint(reader: &mut impl Read) -> io::Result<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = read_single_byte(reader)?;
        let part = u64::from(byte & 0x7f);
        if shift >= 64 || part > (u64::MAX >> shift) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "delta size varint overflow",
            ));
        }
        value |= part << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn read_delta_header_sizes(pack: &mut fs::File) -> Result<(u64, u64), BoundedBlobError> {
    let decoder = flate2::read::ZlibDecoder::new(pack);
    let mut limited = PreflightInflateLimit::new(decoder);
    let base_size = read_stream_delta_varint(&mut limited).map_err(|error| {
        BoundedBlobError::Other(format!("cannot read delta base size varint: {error}"))
    })?;
    let result_size = read_stream_delta_varint(&mut limited).map_err(|error| {
        BoundedBlobError::Other(format!("cannot read delta target size varint: {error}"))
    })?;
    Ok((base_size, result_size))
}

fn too_large_object_error(
    oid: &git_internal::hash::ObjectHash,
    size: u64,
    max_bytes: usize,
) -> BoundedBlobError {
    BoundedBlobError::TooLarge(format!(
        "object {oid} (or its delta base chain) declares {size} bytes, exceeding the {} limit",
        format_budget_limit(max_bytes)
    ))
}

/// Preflight an object AND its entire pack delta chain (`OFS_DELTA` and
/// `REF_DELTA`, across same-pack, cross-pack, loose, and alternate stores)
/// inspecting ONLY headers and delta base/target size varints (never
/// decompressing full object bodies).
///
/// Tracks cumulative live delta instruction streams down the recursion stack
/// and rejects fail-closed BEFORE `load_object` if cumulative peak live memory
/// (`sum(active_deltas) + base + result` at any hop, or `sum(active_deltas) +
/// base_obj` at the non-delta root) exceeds `max_bytes`, if a delta cycle or
/// depth limit is hit, or if any intermediate base is missing/corrupt.
fn preflight_object_chain_within_budget(
    objects_dirs: &[PathBuf],
    oid: &git_internal::hash::ObjectHash,
    max_bytes: usize,
) -> Result<Option<u64>, BoundedBlobError> {
    let mut visited_oids = HashSet::new();
    let mut visited_offsets = HashSet::new();
    preflight_oid_in_dirs(
        objects_dirs,
        oid,
        oid,
        max_bytes,
        0,
        0,
        &mut visited_oids,
        &mut visited_offsets,
    )
}

#[allow(clippy::too_many_arguments)]
fn preflight_oid_in_dirs(
    objects_dirs: &[PathBuf],
    root_oid: &git_internal::hash::ObjectHash,
    oid: &git_internal::hash::ObjectHash,
    max_bytes: usize,
    depth: usize,
    cumulative_delta_bytes: u64,
    visited_oids: &mut HashSet<git_internal::hash::ObjectHash>,
    visited_offsets: &mut HashSet<(PathBuf, u64)>,
) -> Result<Option<u64>, BoundedBlobError> {
    if depth > MAX_PACK_DELTA_CHAIN_DEPTH {
        return Err(BoundedBlobError::Other(format!(
            "delta chain for object {root_oid} exceeds maximum depth of {MAX_PACK_DELTA_CHAIN_DEPTH}"
        )));
    }
    if !visited_oids.insert(*oid) {
        return Err(BoundedBlobError::Other(format!(
            "delta cycle detected while preflighting object {root_oid}"
        )));
    }
    let result = (|| {
        for objects_dir in objects_dirs {
            if let Some(size) = read_loose_declared_size(objects_dir, oid)? {
                let peak = cumulative_delta_bytes
                    .checked_add(size)
                    .filter(|&v| v <= max_bytes as u64);
                if peak.is_none() {
                    return Err(too_large_object_error(
                        root_oid,
                        cumulative_delta_bytes.saturating_add(size),
                        max_bytes,
                    ));
                }
                return Ok(Some(size));
            }
            let indexes = list_pack_indexes(objects_dir).map_err(|error| {
                BoundedBlobError::Other(format!("cannot list pack indexes: {error}"))
            })?;
            for idx_path in indexes {
                if let Some(offset) = lookup_pack_offset_in_idx(&idx_path, oid)? {
                    let pack_path = idx_path.with_extension("pack");
                    let size = preflight_pack_offset(
                        objects_dirs,
                        root_oid,
                        &pack_path,
                        &idx_path,
                        offset,
                        max_bytes,
                        depth,
                        cumulative_delta_bytes,
                        visited_oids,
                        visited_offsets,
                    )?;
                    return Ok(Some(size));
                }
            }
        }
        Ok(None)
    })();
    visited_oids.remove(oid);
    result
}

#[allow(clippy::too_many_arguments)]
fn preflight_pack_offset(
    objects_dirs: &[PathBuf],
    root_oid: &git_internal::hash::ObjectHash,
    pack_path: &Path,
    idx_path: &Path,
    offset: u64,
    max_bytes: usize,
    depth: usize,
    cumulative_delta_bytes: u64,
    visited_oids: &mut HashSet<git_internal::hash::ObjectHash>,
    visited_offsets: &mut HashSet<(PathBuf, u64)>,
) -> Result<u64, BoundedBlobError> {
    use std::io::{Seek, SeekFrom};

    if depth > MAX_PACK_DELTA_CHAIN_DEPTH {
        return Err(BoundedBlobError::Other(format!(
            "delta chain for object {root_oid} exceeds maximum depth of {MAX_PACK_DELTA_CHAIN_DEPTH}"
        )));
    }
    let offset_key = (pack_path.to_path_buf(), offset);
    if !visited_offsets.insert(offset_key.clone()) {
        return Err(BoundedBlobError::Other(format!(
            "pack delta cycle detected at offset {offset} for object {root_oid}"
        )));
    }
    let check_hop_peak = |encoded_size: u64,
                          declared_base: u64,
                          declared_result: u64|
     -> Result<u64, BoundedBlobError> {
        let next_deltas = cumulative_delta_bytes
            .checked_add(encoded_size)
            .filter(|&v| v <= max_bytes as u64)
            .ok_or_else(|| {
                too_large_object_error(
                    root_oid,
                    cumulative_delta_bytes.saturating_add(encoded_size),
                    max_bytes,
                )
            })?;
        let hop_peak = next_deltas
            .checked_add(declared_base)
            .and_then(|v| v.checked_add(declared_result))
            .filter(|&v| v <= max_bytes as u64);
        if hop_peak.is_none() {
            return Err(too_large_object_error(
                root_oid,
                next_deltas
                    .saturating_add(declared_base)
                    .saturating_add(declared_result),
                max_bytes,
            ));
        }
        Ok(next_deltas)
    };
    let result = (|| {
        let mut pack = fs::File::open(pack_path)
            .map_err(|error| BoundedBlobError::Other(format!("cannot open packfile: {error}")))?;
        pack.seek(SeekFrom::Start(offset))
            .map_err(|error| BoundedBlobError::Other(format!("cannot seek packfile: {error}")))?;
        let (kind, encoded_size) = read_pack_entry_type_and_size(&mut pack).map_err(|error| {
            BoundedBlobError::Other(format!("invalid pack entry header at {offset}: {error}"))
        })?;
        match kind {
            1..=4 => {
                let peak = cumulative_delta_bytes
                    .checked_add(encoded_size)
                    .filter(|&v| v <= max_bytes as u64);
                if peak.is_none() {
                    return Err(too_large_object_error(
                        root_oid,
                        cumulative_delta_bytes.saturating_add(encoded_size),
                        max_bytes,
                    ));
                }
                Ok(encoded_size)
            }
            6 => {
                let distance = read_pack_ofs_distance(&mut pack).map_err(|error| {
                    BoundedBlobError::Other(format!("invalid OFS_DELTA distance: {error}"))
                })?;
                if distance == 0 {
                    return Err(BoundedBlobError::Other(format!(
                        "invalid zero OFS_DELTA distance at offset {offset}"
                    )));
                }
                let base_offset = offset.checked_sub(distance).ok_or_else(|| {
                    BoundedBlobError::Other(format!(
                        "OFS_DELTA base offset underflow at offset {offset}"
                    ))
                })?;
                let (declared_base, declared_result) = read_delta_header_sizes(&mut pack)?;
                let next_deltas = check_hop_peak(encoded_size, declared_base, declared_result)?;
                drop(pack);
                let actual_base = preflight_pack_offset(
                    objects_dirs,
                    root_oid,
                    pack_path,
                    idx_path,
                    base_offset,
                    max_bytes,
                    depth + 1,
                    next_deltas,
                    visited_oids,
                    visited_offsets,
                )?;
                if actual_base != declared_base {
                    return Err(BoundedBlobError::Other(format!(
                        "OFS_DELTA at offset {offset} declares base size {declared_base}, but base has size {actual_base}"
                    )));
                }
                Ok(declared_result)
            }
            7 => {
                let hash_kind = git_internal::hash::get_hash_kind();
                let mut base_hash_bytes = vec![0u8; hash_kind.size()];
                pack.read_exact(&mut base_hash_bytes).map_err(|error| {
                    BoundedBlobError::Other(format!("invalid REF_DELTA base hash: {error}"))
                })?;
                let base_oid = git_internal::hash::ObjectHash::from_bytes_for_kind(
                    hash_kind,
                    &base_hash_bytes,
                )
                .map_err(|error| {
                    BoundedBlobError::Other(format!("invalid REF_DELTA base hash: {error}"))
                })?;
                let (declared_base, declared_result) = read_delta_header_sizes(&mut pack)?;
                let next_deltas = check_hop_peak(encoded_size, declared_base, declared_result)?;
                drop(pack);
                let actual_base =
                    if let Some(base_offset) = lookup_pack_offset_in_idx(idx_path, &base_oid)? {
                        preflight_pack_offset(
                            objects_dirs,
                            root_oid,
                            pack_path,
                            idx_path,
                            base_offset,
                            max_bytes,
                            depth + 1,
                            next_deltas,
                            visited_oids,
                            visited_offsets,
                        )?
                    } else {
                        preflight_oid_in_dirs(
                            objects_dirs,
                            root_oid,
                            &base_oid,
                            max_bytes,
                            depth + 1,
                            next_deltas,
                            visited_oids,
                            visited_offsets,
                        )?
                        .ok_or_else(|| {
                            BoundedBlobError::Other(format!(
                                "REF_DELTA base object {base_oid} for {root_oid} is missing"
                            ))
                        })?
                    };
                if actual_base != declared_base {
                    return Err(BoundedBlobError::Other(format!(
                        "REF_DELTA at offset {offset} declares base size {declared_base}, but base has size {actual_base}"
                    )));
                }
                Ok(declared_result)
            }
            other => Err(BoundedBlobError::Other(format!(
                "unsupported pack object type {other} at offset {offset}"
            ))),
        }
    })();
    visited_offsets.remove(&offset_key);
    result
}

/// Load a blob object from the local object store under a strict `max_bytes`
/// cap BEFORE materializing its payload bytes.
///
/// - Loose objects are header-checked and stream-inflated via
///   `read_git_object_bounded_validated` (rejecting declared sizes above
///   `max_bytes` before allocating a body buffer).
/// - Packed and alternate objects are preflighted across their entire delta
///   chain (`OFS_DELTA` and `REF_DELTA`, headers/varints only) so any
///   oversized target, delta stream, or intermediate/base object is rejected
///   without ever calling `load_object`.
fn load_blob_bounded(
    oid: &git_internal::hash::ObjectHash,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedBlobError> {
    let mut preflighted = false;
    if let Ok(storage) = util::try_get_storage_path(None) {
        let hex = oid.to_string();
        let loose_path = storage.join("objects").join(&hex[..2]).join(&hex[2..]);
        if loose_path.is_file() {
            match crate::utils::object::read_git_object_bounded_validated(
                &storage,
                oid,
                max_bytes as u64,
            ) {
                Ok((kind, bytes)) => {
                    if kind != "blob" {
                        return Err(BoundedBlobError::Other(format!(
                            "object {oid} is a {kind}, expected blob"
                        )));
                    }
                    return Ok(bytes);
                }
                Err(error) => {
                    let msg = error.to_string();
                    if msg.contains("exceeding the ") || msg.contains("exceeds this platform") {
                        return Err(BoundedBlobError::TooLarge(format!(
                            "object {oid} exceeds the {} limit",
                            format_budget_limit(max_bytes)
                        )));
                    }
                    return Err(BoundedBlobError::Other(msg));
                }
            }
        }
        let objects_dirs = local_object_dirs(&storage);
        if preflight_object_chain_within_budget(&objects_dirs, oid, max_bytes)?.is_some() {
            preflighted = true;
        }
    }

    if !preflighted {
        let storage =
            util::objects_storage().map_err(|error| BoundedBlobError::Other(error.to_string()))?;
        let size = storage
            .object_size(oid)
            .map_err(|error| BoundedBlobError::Other(error.to_string()))?;
        let Some(size) = size else {
            return Err(BoundedBlobError::NotFound(format!(
                "object {oid} not found"
            )));
        };
        if size > max_bytes as u64 {
            return Err(BoundedBlobError::TooLarge(format!(
                "object {oid} declares {size} bytes, exceeding the {} limit",
                format_budget_limit(max_bytes)
            )));
        }
    }

    let blob: git_internal::internal::object::blob::Blob = crate::command::load_object(oid)
        .map_err(|error| match error {
            git_internal::errors::GitError::ObjectNotFound(_) => {
                BoundedBlobError::NotFound(error.to_string())
            }
            other => BoundedBlobError::Other(other.to_string()),
        })?;
    if blob.data.len() > max_bytes {
        return Err(BoundedBlobError::TooLarge(format!(
            "object {oid} exceeds the {} limit",
            format_budget_limit(max_bytes)
        )));
    }
    Ok(blob.data)
}

/// Resolve a (possibly abbreviated) blob id from an `index` header against the
/// local object store (both loose objects and packfiles, including alternates)
/// under a strict `max_bytes` cap. Returns:
/// - `Ok(Some(bytes))` when uniquely found and `<= max_bytes`
/// - `Ok(None)` when absent or ambiguous
/// - `Err(msg)` when scanning or reading the local object store fails (e.g.
///   corrupt/unreadable pack index or directory) or when the object exceeds
///   `max_bytes`.
fn resolve_local_base_blob_bounded(
    oid_prefix: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let Ok(storage) = util::try_get_storage_path(None) else {
        return Ok(None);
    };
    let objects_dirs = local_object_dirs(&storage);
    let Some(full) = resolve_object_prefix_in_dirs(&objects_dirs, oid_prefix)? else {
        return Ok(None);
    };
    match load_blob_bounded(&full, max_bytes) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(BoundedBlobError::NotFound(_)) => Ok(None),
        Err(BoundedBlobError::TooLarge(msg) | BoundedBlobError::Other(msg)) => Err(msg),
    }
}

/// PD-09 ③: resolve a (possibly abbreviated) blob id from an `index`
/// header against the LOCAL object store and return the blob's bytes under
/// `MAX_TOTAL_PATCH_DECODED_BYTES`. Abbreviations resolve only when
/// unambiguous; missing or ambiguous prefixes return `Ok(None)`, while
/// scan/corrupt-index/budget errors return `Err` so callers fail closed.
pub(crate) fn resolve_local_base_blob(oid_prefix: &str) -> Result<Option<Vec<u8>>, String> {
    resolve_local_base_blob_bounded(oid_prefix, MAX_TOTAL_PATCH_DECODED_BYTES)
}

fn collect_pack_idx_prefix_matches(
    idx_path: &Path,
    prefix_lower: &str,
    first_byte: u8,
    matches: &mut HashSet<git_internal::hash::ObjectHash>,
) -> Result<bool, String> {
    use std::io::{Seek, SeekFrom};

    let mut file = fs::File::open(idx_path)
        .map_err(|error| format!("cannot open pack index '{}': {error}", idx_path.display()))?;
    let Some(header) = PackIdxHeader::read(&mut file)
        .map_err(|error| format!("cannot read pack index '{}': {error}", idx_path.display()))?
    else {
        return Err(format!(
            "unsupported pack index format in '{}'",
            idx_path.display()
        ));
    };
    let hash_kind = git_internal::hash::get_hash_kind();
    if header.hash_len != hash_kind.size() {
        return Err(format!(
            "pack index '{}' hash length {} does not match repository hash length {}",
            idx_path.display(),
            header.hash_len,
            hash_kind.size()
        ));
    }
    let (start, end) = header.bucket(first_byte);
    let names_at = header.names_offset();
    let hash_len_u64 = header.hash_len as u64;
    let mut entry_hash = vec![0u8; header.hash_len];

    for pos in start..end {
        let seek_pos = if header.version2 {
            names_at + pos * hash_len_u64
        } else {
            names_at + pos * 24 + 4
        };
        file.seek(SeekFrom::Start(seek_pos))
            .map_err(|error| format!("cannot seek pack index '{}': {error}", idx_path.display()))?;
        file.read_exact(&mut entry_hash)
            .map_err(|error| format!("truncated pack index '{}': {error}", idx_path.display()))?;
        let oid = git_internal::hash::ObjectHash::from_bytes_for_kind(hash_kind, &entry_hash)
            .map_err(|error| {
                format!(
                    "invalid object hash in pack index '{}': {error}",
                    idx_path.display()
                )
            })?;
        if oid.to_string().starts_with(prefix_lower) {
            matches.insert(oid);
            if matches.len() > 1 {
                return Ok(false); // ambiguous
            }
        }
    }
    Ok(true)
}

fn resolve_object_prefix_in_dirs(
    objects_dirs: &[PathBuf],
    prefix: &str,
) -> Result<Option<git_internal::hash::ObjectHash>, String> {
    if prefix.len() < 4 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let prefix_lower = prefix.to_ascii_lowercase();
    if let Ok(full) = crate::internal::object_format::parse_repo_oid(&prefix_lower) {
        return Ok(Some(full));
    }
    let Ok(first_byte) = u8::from_str_radix(&prefix_lower[..2], 16) else {
        return Ok(None);
    };
    let rest = &prefix_lower[2..];
    let mut matches: HashSet<git_internal::hash::ObjectHash> = HashSet::new();

    for objects_dir in objects_dirs {
        // 1. Loose objects in `<objects_dir>/<xx>/`. Missing fanout is normal;
        // any other I/O error fails closed so hidden matches cannot make an
        // ambiguous prefix look unique.
        let fanout = objects_dir.join(&prefix_lower[..2]);
        match fs::read_dir(&fanout) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.map_err(|error| {
                        format!(
                            "cannot read loose object directory '{}': {error}",
                            fanout.display()
                        )
                    })?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if name.starts_with(rest)
                        && let Ok(oid) = crate::internal::object_format::parse_repo_oid(&format!(
                            "{}{name}",
                            &prefix_lower[..2]
                        ))
                    {
                        matches.insert(oid);
                        if matches.len() > 1 {
                            return Ok(None); // ambiguous
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot scan loose object directory '{}': {error}",
                    fanout.display()
                ));
            }
        }

        // 2. Pack index files in `<objects_dir>/pack/*.idx`.
        let indexes = list_pack_indexes(objects_dir).map_err(|error| {
            format!(
                "cannot scan pack directory in '{}': {error}",
                objects_dir.display()
            )
        })?;
        for idx_path in indexes {
            if !collect_pack_idx_prefix_matches(&idx_path, &prefix_lower, first_byte, &mut matches)?
            {
                return Ok(None); // ambiguous
            }
        }
    }

    if matches.len() == 1 {
        Ok(matches.into_iter().next())
    } else {
        Ok(None)
    }
}

/// Decode one leading Git C-style double-quoted segment (`"..."`), returning
/// `(decoded_utf8, remainder_after_closing_quote)` (`GAW-08` / `DEFER-AP-01`).
///
/// Supports Git's `quote.c:unquote_c_style` escape set:
/// - Single-letter escapes: `\"`, `\\`, `\a`, `\b`, `\f`, `\n`, `\r`, `\t`, `\v`
/// - 3-digit octal byte escapes: `\000`..`\377` decoded into raw bytes and
///   validated as UTF-8
///
/// Rejects empty quotes (`""`), unclosed quotes, truncated or unknown escapes,
/// out-of-range octal escapes (`\400`..`\777`), NUL bytes (`\0` / `\000`), and
/// invalid UTF-8 sequences.
fn unquote_c_style_prefix(raw: &str) -> Result<(String, &str), String> {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Err(format!("expected quoted patch header path: '{raw}'"));
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 1usize;
    while idx < bytes.len() {
        match bytes[idx] {
            b'"' => {
                if out.is_empty() {
                    return Err(format!(
                        "malformed quoted patch header path (empty quote): '{raw}'"
                    ));
                }
                let decoded = String::from_utf8(out).map_err(|_| {
                    format!("invalid UTF-8 byte sequence in quoted patch path: '{raw}'")
                })?;
                return Ok((decoded, &raw[idx + 1..]));
            }
            0 => {
                return Err(format!("refusing NUL byte in patch path '{raw}'"));
            }
            b'\\' => {
                idx += 1;
                let Some(&esc) = bytes.get(idx) else {
                    return Err(format!(
                        "malformed quoted patch header path (truncated escape): '{raw}'"
                    ));
                };
                match esc {
                    b'a' => {
                        out.push(0x07);
                        idx += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        idx += 1;
                    }
                    b'f' => {
                        out.push(0x0c);
                        idx += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        idx += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        idx += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        idx += 1;
                    }
                    b'v' => {
                        out.push(0x0b);
                        idx += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        idx += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        idx += 1;
                    }
                    b'0'..=b'3' => {
                        let (Some(&d2), Some(&d3)) = (bytes.get(idx + 1), bytes.get(idx + 2))
                        else {
                            return Err(format!(
                                "malformed quoted patch header path (truncated octal escape): '{raw}'"
                            ));
                        };
                        if !(b'0'..=b'7').contains(&d2) || !(b'0'..=b'7').contains(&d3) {
                            return Err(format!(
                                "malformed quoted patch header path (invalid octal escape): '{raw}'"
                            ));
                        }
                        let byte_val = ((esc - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                        if byte_val == 0 {
                            return Err(format!(
                                "refusing NUL byte (\\000) in quoted patch path '{raw}'"
                            ));
                        }
                        out.push(byte_val);
                        idx += 3;
                    }
                    _ => {
                        return Err(format!(
                            "malformed quoted patch header path (invalid escape sequence): '{raw}'"
                        ));
                    }
                }
            }
            b => {
                out.push(b);
                idx += 1;
            }
        }
    }
    Err(format!(
        "malformed quoted patch header path (unclosed quote): '{raw}'"
    ))
}

/// Unquote a quoted-prefix (`"a/"sub/file1`, `"b/"sub/file1`) or full Git
/// C-style quoted (`"a/s\303\274b/file"`, `"a/say\"hi\".txt"`) patch header
/// path (`ADR-AP-02` / `AP-03` / `GAW-08`).
///
/// Unclosed, empty, or stray quotes, invalid C-style/octal escapes, NUL bytes,
/// and invalid UTF-8 byte sequences are rejected so malformed headers fail
/// closed with zero writes.
fn unquote_header_path(raw: &str) -> Result<String, String> {
    if !raw.starts_with('"') {
        if raw.contains('"') {
            return Err(format!(
                "malformed quoted patch header path (unexpected quote): '{raw}'"
            ));
        }
        if raw.contains('\0') {
            return Err(format!("refusing NUL byte in patch path '{raw}'"));
        }
        return Ok(raw.to_string());
    }
    let (quoted_part, remainder) = unquote_c_style_prefix(raw)?;
    if remainder.contains('"') {
        return Err(format!(
            "malformed quoted patch header path (unexpected quote): '{raw}'"
        ));
    }
    if remainder.contains('\0') {
        return Err(format!("refusing NUL byte in patch path '{raw}'"));
    }
    if !remainder.is_empty() && !quoted_part.ends_with('/') {
        return Err(format!(
            "malformed quoted-prefix patch header path: '{raw}'"
        ));
    }
    Ok(format!("{quoted_part}{remainder}"))
}

/// Unquote a `diff --git <left> <right>` header tail when either side uses
/// quoted-prefix or full Git C-style quoted syntax (including escaped quotes,
/// spaces, and octal UTF-8 sequences inside `"..."`).
fn unquote_diff_git_header_sides(rest: &str) -> Result<(String, String), String> {
    if rest.starts_with('"') {
        let (quoted_part, tail) = unquote_c_style_prefix(rest)?;
        let (left, right_rest) = if let Some(right_rest) = tail.strip_prefix(' ') {
            (quoted_part, right_rest)
        } else if quoted_part.ends_with('/') {
            let Some((left_suffix, right_rest)) = tail.split_once(' ') else {
                return Err(format!(
                    "malformed quoted path in 'diff --git' header: '{rest}'"
                ));
            };
            if left_suffix.contains('"') {
                return Err(format!(
                    "malformed quoted path in 'diff --git' header (unexpected quote): '{rest}'"
                ));
            }
            if left_suffix.contains('\0') {
                return Err(format!("refusing NUL byte in 'diff --git' header '{rest}'"));
            }
            (format!("{quoted_part}{left_suffix}"), right_rest)
        } else {
            return Err(format!(
                "malformed quoted-prefix path in 'diff --git' header: '{rest}'"
            ));
        };
        let right = unquote_header_path(right_rest)?;
        return Ok((left, right));
    }

    if let Some((left_raw, right_after_quote)) = rest.split_once(" \"") {
        if left_raw.contains('"') {
            return Err(format!(
                "malformed quoted path in 'diff --git' header (unexpected quote): '{rest}'"
            ));
        }
        if left_raw.contains('\0') {
            return Err(format!("refusing NUL byte in 'diff --git' header '{rest}'"));
        }
        let right = unquote_header_path(&format!("\"{right_after_quote}"))?;
        return Ok((left_raw.to_string(), right));
    }

    Err(format!(
        "malformed quoted path in 'diff --git' header (unexpected quote): '{rest}'"
    ))
}

/// Whether an unquoted header path can safely be inlined directly into a
/// line-oriented unified diff header without breaking re-parsing or `diffy`.
///
/// Rejects decoded CR/LF bytes (preventing header line injection). Returns
/// `Ok(false)` when keeping the validated C-quoted token verbatim is required
/// (paths containing literal `"`, `\t`, leading/trailing spaces, or `" b/"`),
/// allowing downstream parsers (`parse_diff_git_sides`, `strip_validated_raw_path`,
/// `strip_bare_header_path`) to unquote cleanly without double-unquoting.
fn can_inline_unquoted_header_path(path: &str) -> Result<bool, String> {
    if path.contains('\n') || path.contains('\r') {
        return Err(format!(
            "patch header path containing CR/LF control characters is not supported: '{path}'"
        ));
    }
    Ok(!path.contains('"')
        && !path.contains('\\')
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f)
        && !path.starts_with(' ')
        && !path.ends_with(' ')
        && !path.contains(" b/"))
}

/// Split a `--- ` / `+++ ` header tail into `(raw_path, optional_tab_suffix)`,
/// respecting C-style quotes so any tab inside quotes is not mistaken for a
/// timestamp separator.
fn split_header_path_and_tab_suffix(rest: &str) -> (&str, &str) {
    if rest.starts_with('"') {
        let bytes = rest.as_bytes();
        let mut idx = 1usize;
        while idx < bytes.len() {
            match bytes[idx] {
                b'\\' => idx = (idx + 2).min(bytes.len()),
                b'"' => {
                    let after_close = idx + 1;
                    if let Some(rel_tab) = rest[after_close..].find('\t') {
                        let split_at = after_close + rel_tab;
                        return (&rest[..split_at], &rest[split_at..]);
                    }
                    return (rest, "");
                }
                _ => idx += 1,
            }
        }
        // Unclosed quote: return the full tail so `unquote_header_path` reports it.
        return (rest, "");
    }
    match rest.find('\t') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    }
}

/// Normalize and validate quoted headers (`"a/"sub/file1`, `"a/s\303\274b/file"`,
/// `"a/say\"hi\".txt"`) inside a single patch section BEFORE `diffy` or
/// extended-header parsing (`ADR-AP-03`, `GAW-08`).
/// Stops scanning headers at the first hunk (`@@ `) or `GIT binary patch` so
/// patch body content is never modified. Zero-alloc fast path when no header
/// line contains `"`.
fn normalize_section_quoted_prefixes(section: &str) -> Result<std::borrow::Cow<'_, str>, String> {
    let mut needs_rewrite = false;
    for line in section.lines() {
        if line.starts_with("@@ ") || line == "GIT binary patch" {
            break;
        }
        if (line.starts_with("diff --git ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ")
            || line.starts_with("copy from ")
            || line.starts_with("copy to "))
            && line.contains('"')
        {
            needs_rewrite = true;
            break;
        }
    }
    if !needs_rewrite {
        return Ok(std::borrow::Cow::Borrowed(section));
    }

    let mut out = String::with_capacity(section.len());
    let mut in_headers = true;
    for line in section.split_inclusive('\n') {
        if !in_headers {
            out.push_str(line);
            continue;
        }
        let (body, eol) = if let Some(stripped) = line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };
        if body.starts_with("@@ ") || body == "GIT binary patch" {
            in_headers = false;
            out.push_str(line);
            continue;
        }
        if let Some(rest) = body.strip_prefix("diff --git ")
            && rest.contains('"')
        {
            let (left, right) = unquote_diff_git_header_sides(rest)?;
            let inline_left = can_inline_unquoted_header_path(&left)?;
            let inline_right = can_inline_unquoted_header_path(&right)?;
            if inline_left && inline_right {
                out.push_str("diff --git ");
                out.push_str(&left);
                out.push(' ');
                out.push_str(&right);
                out.push_str(eol);
            } else {
                out.push_str(line);
            }
            continue;
        }
        if let Some((prefix, rest)) = body
            .strip_prefix("--- ")
            .map(|rest| ("--- ", rest))
            .or_else(|| body.strip_prefix("+++ ").map(|rest| ("+++ ", rest)))
        {
            let (raw_path, tab_suffix) = split_header_path_and_tab_suffix(rest);
            if raw_path.contains('"') {
                let unquoted = unquote_header_path(raw_path)?;
                if can_inline_unquoted_header_path(&unquoted)? {
                    out.push_str(prefix);
                    out.push_str(&unquoted);
                    out.push_str(tab_suffix);
                    out.push_str(eol);
                } else {
                    out.push_str(line);
                }
                continue;
            }
        }
        let mut handled_bare = false;
        for keyword in ["rename from ", "rename to ", "copy from ", "copy to "] {
            if let Some(rest) = body.strip_prefix(keyword)
                && rest.contains('"')
            {
                let unquoted = unquote_header_path(rest.trim())?;
                if can_inline_unquoted_header_path(&unquoted)? {
                    out.push_str(keyword);
                    out.push_str(&unquoted);
                    out.push_str(eol);
                } else {
                    out.push_str(line);
                }
                handled_bare = true;
                break;
            }
        }
        if !handled_bare {
            out.push_str(line);
        }
    }
    Ok(std::borrow::Cow::Owned(out))
}

/// Normalize quoted-prefix headers across all sections of a patch text.
fn normalize_patch_quoted_prefixes(patch_text: &str) -> Result<std::borrow::Cow<'_, str>, String> {
    let sections = split_file_patches(patch_text);
    let mut normalized: Vec<std::borrow::Cow<'_, str>> = Vec::with_capacity(sections.len());
    let mut changed = false;
    for section in &sections {
        let norm = normalize_section_quoted_prefixes(section)?;
        if matches!(norm, std::borrow::Cow::Owned(_)) {
            changed = true;
        }
        normalized.push(norm);
    }
    if !changed {
        return Ok(std::borrow::Cow::Borrowed(patch_text));
    }
    let mut out = String::with_capacity(patch_text.len());
    for section in normalized {
        out.push_str(&section);
    }
    Ok(std::borrow::Cow::Owned(out))
}

/// Split a (possibly multi-file) unified diff into per-file sections along with
/// each section's 1-based starting line number in `patch`, preserving exact
/// line endings (`\r\n` vs `\n`) on every line (SAA-09).
fn split_file_patches_with_lines(patch: &str) -> Vec<(usize, String)> {
    let lines: Vec<&str> = patch.split_inclusive('\n').collect();
    let git_style = lines.iter().any(|line| line.starts_with("diff --git "));

    let mut starts: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let is_start = if git_style {
            line.starts_with("diff --git ")
        } else {
            line.starts_with("--- ")
                && lines
                    .get(index + 1)
                    .is_some_and(|next| next.starts_with("+++ "))
        };
        if is_start {
            starts.push(index);
        }
    }

    if starts.is_empty() {
        return vec![(1, patch.to_string())];
    }

    let mut sections = Vec::with_capacity(starts.len());
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(lines.len());
        sections.push((start + 1, lines[start..end].concat()));
    }
    sections
}

/// Split a (possibly multi-file) unified diff into per-file sections while
/// preserving exact line endings (`\r\n` vs `\n`) on every line. Git-style
/// diffs split on `diff --git `; plain diffs split on a `--- ` line immediately
/// followed by `+++ ` (so a `--- ...` content-removal line is not mistaken for a
/// file header).
fn split_file_patches(patch: &str) -> Vec<String> {
    split_file_patches_with_lines(patch)
        .into_iter()
        .map(|(_, section)| section)
        .collect()
}

/// Validate a raw header path (rejecting absolute paths and NUL bytes BEFORE
/// `-p<n>` stripping) and strip `strip` leading components.
fn strip_validated_raw_path(raw: &str, strip: u32) -> Result<Option<String>, String> {
    let decoded;
    let effective = if raw.starts_with('"') {
        decoded = unquote_header_path(raw)?;
        decoded.as_str()
    } else {
        raw
    };
    if is_absolute_or_rooted_patch_path(effective) || effective.contains('\0') {
        return Err(format!("refusing absolute or NUL patch path '{effective}'"));
    }
    Ok(strip_path(effective, strip))
}

/// Resolve the target path of a file patch, stripping `strip` leading
/// components.
///
/// For `diff --git` sections, picks the modified side (or original side when
/// modified is `/dev/null`).
///
/// For traditional (`---`/`+++` without `diff --git`) unified diffs, follows
/// Git's syntax-first selection (`apply.c:666-714,732-753,868-912`, ADR-AP-02)
/// without probing the working tree:
/// - `--- /dev/null` selects the stripped `+++` (new) path (creation).
/// - `+++ /dev/null` selects the stripped `---` (old) path (deletion).
/// - When both sides resolve after `-p<n>` stripping and the shorter `old`
///   path is a prefix of `new`, prefers `old`.
/// - Otherwise selects the resolved `new` path, falling back to `old` when
///   `new` lacks enough components to strip.
fn patch_target(
    patch: &diffy::Patch<'_, str>,
    strip: u32,
    is_git_diff: bool,
) -> Result<String, String> {
    let old_raw = patch.original();
    let new_raw = patch.modified();

    if old_raw == Some("/dev/null") && new_raw == Some("/dev/null") {
        return Err("patch has '/dev/null' on both sides".to_string());
    }

    if is_git_diff {
        let deleted = new_raw == Some("/dev/null");
        let raw = if deleted { old_raw } else { new_raw };
        let raw = raw.ok_or_else(|| "patch is missing a target filename".to_string())?;
        return strip_validated_raw_path(raw, strip)?
            .ok_or_else(|| format!("cannot strip {strip} path component(s) from '{raw}'"));
    }

    // Traditional unified diff: `/dev/null` unambiguously selects the other side.
    if new_raw == Some("/dev/null") {
        let raw = old_raw.ok_or_else(|| "patch is missing a target filename".to_string())?;
        return strip_validated_raw_path(raw, strip)?
            .ok_or_else(|| format!("cannot strip {strip} path component(s) from '{raw}'"));
    }
    if old_raw == Some("/dev/null") {
        let raw = new_raw.ok_or_else(|| "patch is missing a target filename".to_string())?;
        return strip_validated_raw_path(raw, strip)?
            .ok_or_else(|| format!("cannot strip {strip} path component(s) from '{raw}'"));
    }

    let old_parsed = match old_raw {
        Some(raw) => strip_validated_raw_path(raw, strip)?,
        None => None,
    };
    let new_parsed = match new_raw {
        Some(raw) => strip_validated_raw_path(raw, strip)?,
        None => None,
    };

    match (old_parsed, new_parsed) {
        (Some(old), Some(new)) => {
            if old.len() < new.len() && new.starts_with(&old) {
                Ok(old)
            } else {
                Ok(new)
            }
        }
        (Some(old), None) => Ok(old),
        (None, Some(new)) => Ok(new),
        (None, None) => match new_raw.or(old_raw) {
            Some(raw) => Err(format!(
                "cannot strip {strip} path component(s) from '{raw}'"
            )),
            None => Err("patch is missing a target filename".to_string()),
        },
    }
}

/// Strip `n` leading slash-separated components from a patch path.
fn strip_path(path: &str, n: u32) -> Option<String> {
    let components: Vec<&str> = path.split('/').collect();
    if components.len() <= n as usize {
        return None;
    }
    Some(components[n as usize..].join("/"))
}

/// Resolve a stripped patch path against the worktree and reject anything that
/// escapes it, contains a NUL, a raw Windows separator, or a repository
/// metadata directory (`.libra` / `.git`). Full NTFS portability is enforced
/// later by `guard_worktree_paths` under the configured `core.protectNTFS`
/// policy.
fn resolve_safe(target: &str, workdir: &Path) -> Result<PathBuf, String> {
    if target.is_empty() || target.contains('\0') {
        return Err(format!("invalid target path '{target}'"));
    }
    #[cfg(windows)]
    if target.contains('\\') {
        return Err(format!(
            "refusing patch path with raw backslash separator: '{target}'"
        ));
    }
    let target_path = Path::new(target);
    if target_path.is_absolute()
        || target
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
        || target_path.components().any(|component| {
            matches!(
                component,
                Component::Prefix(_)
                    | Component::RootDir
                    | Component::ParentDir
                    | Component::CurDir
            )
        })
    {
        return Err(format!(
            "refusing non-canonical or outside-worktree patch path: '{target}'"
        ));
    }
    for metadata_dir in [util::ROOT_DIR, ".git"] {
        if target
            .split('/')
            .any(|component| component.eq_ignore_ascii_case(metadata_dir))
        {
            return Err(format!(
                "refusing to patch inside {metadata_dir}: '{target}'"
            ));
        }
    }
    let absolute = workdir.join(target_path);
    if !util::is_sub_path(&absolute, workdir) {
        return Err(format!(
            "refusing to patch outside the working tree: '{target}'"
        ));
    }
    Ok(absolute)
}

/// Validate a previously parsed target against the current worktree path
/// topology. Sequencer cleanup re-runs this because an ancestor can be replaced
/// with a symlink while an operation is stopped.
pub(crate) fn validate_patch_target(target: &str, workdir: &Path) -> Result<PathBuf, String> {
    let absolute = resolve_safe(target, workdir)?;
    reject_symlink_components(target, workdir)?;
    Ok(absolute)
}

/// Refuse existing symlinks in a patch path. Lexical containment alone is not
/// sufficient for a writing caller because `dir/link/file` could otherwise
/// escape the worktree through `link`.
fn reject_symlink_components(target: &str, workdir: &Path) -> Result<(), String> {
    let mut current = workdir.to_path_buf();
    for component in Path::new(target).components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "refusing symlink patch path '{}': '{}' is a symlink",
                    target,
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(format!(
                    "cannot inspect patch path '{}': {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use git_internal::internal::object::blob::Blob;

    use super::*;

    #[test]
    fn default_entry_keeps_binary_threeway_disabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let v1 = b"v1\0\n".to_vec();
        let v2 = b"v2\0\n".to_vec();
        let v3 = b"v3\0\n".to_vec();
        let v1_oid = Blob::from_content_bytes(v1.clone()).id.to_string();
        let v2_oid = Blob::from_content_bytes(v2.clone()).id.to_string();

        let bin_path = dir.path().join("bin.png");
        fs::write(&bin_path, &v3).expect("write v3");

        let patch = format!(
            "diff --git a/bin.png b/bin.png\n\
             index {v1_oid}..{v2_oid} 100644\n\
             Binary files a/bin.png and b/bin.png differ\n"
        );
        let resolver = |oid: &str| -> Result<Option<Vec<u8>>, String> {
            if oid == v1_oid {
                Ok(Some(v1.clone()))
            } else if oid == v2_oid {
                Ok(Some(v2.clone()))
            } else {
                Ok(None)
            }
        };

        // Default shared entry (`am` path) must keep binary three-way fallback disabled.
        let default_err = prepare_patch_opts(
            &patch,
            1,
            dir.path(),
            Some(&resolver as BaseBlobResolver<'_>),
        )
        .expect_err("default entry must reject mismatched binary preimage");
        match &default_err {
            PatchPreparationError::DoesNotApply(msg) | PatchPreparationError::Invalid(msg) => {
                assert!(
                    msg.contains("does not match the current contents"),
                    "unexpected error message: {msg}"
                );
            }
        }
        assert_eq!(
            fs::read(&bin_path).expect("read bin.png after default entry"),
            v3
        );

        // Control: `apply`-dedicated entry enables binary three-way fallback and records conflict.
        let prepared = prepare_patch_for_apply(
            &patch,
            1,
            dir.path(),
            Some(&resolver as BaseBlobResolver<'_>),
            None,
        )
        .expect("apply entry must produce three-way binary conflict");
        assert_eq!(prepared.conflicted(), &["bin.png".to_string()]);
        assert_eq!(
            prepared.conflict_sides().get("bin.png"),
            Some(&ConflictSides {
                base: v1,
                ours: v3,
                theirs: v2,
                base_mode: Some(0o100644),
                theirs_mode: Some(0o100644),
            })
        );
    }

    #[test]
    fn rejects_absolute_and_rooted_patch_paths_before_strip() {
        assert!(strip_validated_raw_path("/abs/evil.txt", 1).is_err());
        assert!(strip_header_path("/abs/evil.txt", 1).is_err());

        #[cfg(windows)]
        for path in [
            r"\abs\evil.txt",
            r"C:\evil.txt",
            "C:evil.txt",
            r"\\server\share\x",
        ] {
            assert!(
                strip_validated_raw_path(path, 1).is_err(),
                "strip_validated_raw_path must reject {path:?}"
            );
            assert!(
                strip_header_path(path, 1).is_err(),
                "strip_header_path must reject {path:?}"
            );
        }
    }

    /// AP-08 AC4: `patch_targets` projects `--directory` AFTER `-p<n>` stripping
    /// and rejects leading `../` directory escapes.
    #[test]
    fn ap08_directory_p3_targets() {
        let patch = concat!(
            "diff --git a/one/two/dir/file b/one/two/dir/file\n",
            "--- a/one/two/dir/file\n",
            "+++ b/one/two/dir/file\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
        );
        let targets = patch_targets_with_directory(patch, 3, Some("./some/sub/"))
            .expect("post-strip --directory projection should succeed");
        assert_eq!(targets, vec!["some/sub/dir/file".to_string()]);

        let err = patch_targets_with_directory(patch, 3, Some("../escape"))
            .expect_err("leading ../ directory escape must be rejected");
        assert!(
            err.contains("unable to normalize directory"),
            "expected 'unable to normalize directory', got: {err}"
        );
    }

    fn encode_test_binary_hunk(kind: &str, payload: &[u8]) -> String {
        use std::io::Write as _;

        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).expect("deflate payload");
        let deflated = encoder.finish().expect("finish deflate");

        let mut out = format!("GIT binary patch\n{kind} {}\n", payload.len());
        for chunk in deflated.chunks(52) {
            let len_char = if chunk.len() <= 26 {
                (b'A' + chunk.len() as u8 - 1) as char
            } else {
                (b'a' + chunk.len() as u8 - 27) as char
            };
            out.push(len_char);
            for group in chunk.chunks(4) {
                let mut buf = [0u8; 4];
                buf[..group.len()].copy_from_slice(group);
                let mut acc = u32::from_be_bytes(buf);
                let mut chars = [0u8; 5];
                for slot in (0..5).rev() {
                    chars[slot] = BASE85_ALPHABET[(acc % 85) as usize];
                    acc /= 85;
                }
                out.push_str(std::str::from_utf8(&chars).expect("ascii"));
            }
            out.push('\n');
        }
        out.push('\n');
        out
    }

    #[cfg(unix)]
    #[test]
    fn prepared_write_refuses_toctou_symlink_parent_on_modify_delete_and_chmod() {
        use std::os::unix::fs::PermissionsExt;

        let work = tempfile::tempdir().expect("work");
        let outside = tempfile::tempdir().expect("outside");
        let outside_victim = outside.path().join("victim.txt");
        fs::write(&outside_victim, b"outside-safe\n").unwrap();
        fs::set_permissions(&outside_victim, fs::Permissions::from_mode(0o644)).unwrap();

        // 1. Modify TOCTOU
        fs::create_dir(work.path().join("sub")).unwrap();
        fs::write(work.path().join("sub/victim.txt"), b"old\n").unwrap();
        let mod_patch = "diff --git a/sub/victim.txt b/sub/victim.txt\n--- a/sub/victim.txt\n+++ b/sub/victim.txt\n@@ -1 +1 @@\n-old\n+new\n";
        let prepared_mod = prepare_patch(mod_patch, 1, work.path()).expect("prepare modify");

        // 2. Delete TOCTOU
        let del_patch = "diff --git a/sub/victim.txt b/sub/victim.txt\ndeleted file mode 100644\n--- a/sub/victim.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n";
        let prepared_del = prepare_patch(del_patch, 1, work.path()).expect("prepare delete");

        // 3. Mode-only chmod TOCTOU
        let chmod_patch =
            "diff --git a/sub/victim.txt b/sub/victim.txt\nold mode 100644\nnew mode 100755\n";
        let prepared_chmod = prepare_patch(chmod_patch, 1, work.path()).expect("prepare chmod");

        // Swap `sub/` for a symlink to `outside/` AFTER preparation, BEFORE `write()`.
        fs::remove_dir_all(work.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), work.path().join("sub")).unwrap();

        prepared_mod
            .write()
            .expect_err("modify must fail closed on TOCTOU symlink parent");
        prepared_del
            .write()
            .expect_err("delete must fail closed on TOCTOU symlink parent");
        prepared_chmod
            .write()
            .expect_err("chmod must fail closed on TOCTOU symlink parent");

        assert_eq!(fs::read(&outside_victim).unwrap(), b"outside-safe\n");
        assert_eq!(
            fs::symlink_metadata(&outside_victim)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
    }

    #[test]
    fn cumulative_memory_budget_rejects_multi_hunk_binary_and_retained_overflow() {
        let dir = tempfile::tempdir().expect("dir");
        let chunk = vec![0u8; 600];
        let hunk1 = encode_test_binary_hunk("literal", &chunk);
        let hunk2 = encode_test_binary_hunk("literal", &chunk);
        let patch = format!(
            "diff --git a/one.bin b/one.bin\nnew file mode 100644\n{hunk1}\
             diff --git a/two.bin b/two.bin\nnew file mode 100644\n{hunk2}"
        );

        // Two 600-byte binary hunks exceed a 1024-byte cumulative budget.
        let err = prepare_patch_with_options_and_budget(
            &patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            1024,
        )
        .expect_err("must reject multi-hunk binary exceeding cumulative budget");
        match err {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("exceeds the 1024 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid, got DoesNotApply: {msg}");
            }
        }
        assert!(!dir.path().join("one.bin").exists());
        assert!(!dir.path().join("two.bin").exists());

        // Retained budget: copying a 600-byte existing file twice exceeds 1024 bytes.
        fs::write(dir.path().join("src.txt"), vec![b'x'; 600]).unwrap();
        let copy_patch = concat!(
            "diff --git a/src.txt b/c1.txt\n",
            "copy from src.txt\n",
            "copy to c1.txt\n",
            "diff --git a/src.txt b/c2.txt\n",
            "copy from src.txt\n",
            "copy to c2.txt\n",
        );
        let err = prepare_patch_with_options_and_budget(
            copy_patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            1024,
        )
        .expect_err("must reject retained output exceeding cumulative budget");
        match err {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("exceeds the 1024 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid, got DoesNotApply: {msg}");
            }
        }

        // Unified total (Finding 2): decoded + retained share ONE cap.
        // 400 decoded + 400 retained = 800 <= 1024, then +300 retained = 1100 > 1024
        // even though decoded (400) and retained (700) are each individually <= 1024.
        let mut budget = PatchMemoryBudget::new(1024);
        budget.charge_decoded(400, "test").expect("400 decoded");
        assert_eq!(budget.remaining_decoded(), 624);
        assert_eq!(budget.remaining_retained(), 624);
        budget.update_retained(0, 400).expect("400 retained");
        assert_eq!(budget.remaining_decoded(), 224);
        assert_eq!(budget.remaining_retained(), 224);
        budget
            .update_retained(0, 300)
            .expect_err("400 decoded + 700 retained must exceed unified 1024 cap");
        budget
            .charge_decoded(300, "test")
            .expect_err("700 decoded + 400 retained must exceed unified 1024 cap");

        fs::write(dir.path().join("small.txt"), vec![b'y'; 300]).unwrap();
        let combined_hunk = encode_test_binary_hunk("literal", &vec![0u8; 400]);
        let combined_patch = format!(
            "diff --git a/b.bin b/b.bin\nnew file mode 100644\n{combined_hunk}\
             diff --git a/small.txt b/copy.txt\ncopy from small.txt\ncopy to copy.txt\n"
        );
        let err = prepare_patch_with_options_and_budget(
            &combined_patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            1024,
        )
        .expect_err("decoded + retained exceeding unified cap must fail");
        match err {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("exceeds the 1024 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid, got DoesNotApply: {msg}");
            }
        }
    }

    #[test]
    fn reverse_patch_enforces_shared_cumulative_budget() {
        let blob_a = vec![b'A'; 400];
        let blob_b = vec![b'B'; 400];
        let oid_a = Blob::from_content_bytes(blob_a.clone()).id.to_string();
        let oid_b = Blob::from_content_bytes(blob_b.clone()).id.to_string();
        let tiny_hunk = encode_test_binary_hunk("literal", b"x");
        let patch = format!(
            "diff --git a/a.bin b/a.bin\nindex {oid_a}..1111111111111111111111111111111111111111 100644\n{tiny_hunk}\
             diff --git a/b.bin b/b.bin\nindex {oid_b}..2222222222222222222222222222222222222222 100644\n{tiny_hunk}"
        );

        let err = reverse_patch_text_with_budget(&patch, 1, 700, |oid, max_bytes| {
            let bytes = if oid == oid_a {
                &blob_a
            } else if oid == oid_b {
                &blob_b
            } else {
                return Ok(None);
            };
            if bytes.len() > max_bytes {
                return Err(format!("blob exceeds {max_bytes} bytes limit"));
            }
            Ok(Some(bytes.clone()))
        })
        .expect_err("multi-section reverse exceeding shared budget must fail");
        assert!(err.contains("limit"), "unexpected error: {err}");
    }

    #[test]
    fn delta_varint_rejects_64bit_shift_overflow() {
        let mut budget = PatchMemoryBudget::new(1024);
        // 9 continuation bytes (0x80) followed by 0x02: `2u64 << 63` would
        // silently wrap to 0 and falsely match an empty base if unchecked.
        let mut wrapping_delta = vec![0x80u8; 9];
        wrapping_delta.push(0x02);
        wrapping_delta.push(0x00); // result_size = 0
        let err = apply_git_delta(&[], &wrapping_delta, &mut budget)
            .expect_err("overflowing varint 0x02 at shift 63 must be rejected");
        match err {
            DeltaApplyError::DoesNotApply(msg) => {
                assert!(msg.contains("oversized delta header"), "msg={msg}");
            }
            DeltaApplyError::BudgetExceeded(msg) => {
                panic!("expected oversized delta header, got BudgetExceeded: {msg}");
            }
        }

        // Also reject continuation bit set at shift == 63 (0x81).
        let mut cont_delta = vec![0x80u8; 9];
        cont_delta.push(0x81);
        cont_delta.push(0x00);
        let err2 = apply_git_delta(&[], &cont_delta, &mut budget)
            .expect_err("continuation bit at shift 63 must be rejected");
        match err2 {
            DeltaApplyError::DoesNotApply(msg) => {
                assert!(msg.contains("oversized delta header"), "msg={msg}");
            }
            DeltaApplyError::BudgetExceeded(msg) => {
                panic!("expected oversized delta header, got BudgetExceeded: {msg}");
            }
        }
    }

    #[test]
    fn bounded_loose_blob_read_rejects_oversized_object_before_materialization() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().expect("dir");
        let payload = vec![b'Z'; 4096];
        let blob = Blob::from_content_bytes(payload.clone());
        let hex = blob.id.to_string();
        let obj_dir = dir.path().join("objects").join(&hex[..2]);
        fs::create_dir_all(&obj_dir).unwrap();
        let mut raw = format!("blob {}\0", payload.len()).into_bytes();
        raw.extend_from_slice(&payload);
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw).unwrap();
        let compressed = enc.finish().unwrap();
        fs::write(obj_dir.join(&hex[2..]), compressed).unwrap();

        // Reading with a 512-byte cap must fail on the header declared size
        // without materializing the 4096-byte payload.
        let err =
            crate::utils::object::read_git_object_bounded_validated(dir.path(), &blob.id, 512)
                .expect_err("oversized loose blob must fail bounded read");
        assert!(
            err.to_string().contains("exceeding the 512-byte"),
            "unexpected error: {err}"
        );

        // Reading with an exact 4096-byte cap succeeds and validates the payload.
        let (kind, bytes) =
            crate::utils::object::read_git_object_bounded_validated(dir.path(), &blob.id, 4096)
                .expect("exact cap should succeed");
        assert_eq!(kind, "blob");
        assert_eq!(bytes.len(), 4096);
    }

    #[test]
    fn recount_preserves_crlf_and_handles_signatures_and_dash_space_deletions() {
        // 1. CRLF preservation
        let crlf_patch =
            "--- a/f.txt\r\n+++ b/f.txt\r\n@@ -1,99 +1,99 @@\r\n a\r\n-b\r\n+B\r\n c\r\n";
        let recounted = preprocess_patch_hunks(crlf_patch, 1, true).expect("recount CRLF");
        assert_eq!(
            recounted,
            "--- a/f.txt\r\n+++ b/f.txt\r\n@@ -1,3 +1,3 @@\r\n a\r\n-b\r\n+B\r\n c\r\n"
        );

        // 2. format-patch LF & CRLF signature footers stop hunk before `-- `
        let fp_lf = "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,99 +1,99 @@\n a\n-b\n+B\n c\n-- \n2.47.0\n\n";
        let recounted_fp = preprocess_patch_hunks(fp_lf, 1, true).expect("recount format-patch LF");
        assert_eq!(
            recounted_fp,
            "diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n"
        );

        let fp_crlf = "diff --git a/f.txt b/f.txt\r\n--- a/f.txt\r\n+++ b/f.txt\r\n@@ -1,99 +1,99 @@\r\n a\r\n-b\r\n+B\r\n c\r\n-- \r\nlibra 0.30.805\r\n\r\n";
        let recounted_fp_crlf =
            preprocess_patch_hunks(fp_crlf, 1, true).expect("recount format-patch CRLF");
        assert_eq!(
            recounted_fp_crlf,
            "diff --git a/f.txt b/f.txt\r\n--- a/f.txt\r\n+++ b/f.txt\r\n@@ -1,3 +1,3 @@\r\n a\r\n-b\r\n+B\r\n c\r\n"
        );

        // 3. Genuine deletion of `- ` followed by signature footer: first `-- ` is deleted line, second stops hunk.
        let dash_before_sig = "diff --git a/d.txt b/d.txt\n--- a/d.txt\n+++ b/d.txt\n@@ -1,99 +1,99 @@\n a\n-- \n-- \n2.47.0\n";
        let recounted_dash =
            preprocess_patch_hunks(dash_before_sig, 1, true).expect("recount -  before signature");
        assert_eq!(
            recounted_dash,
            "diff --git a/d.txt b/d.txt\n--- a/d.txt\n+++ b/d.txt\n@@ -1,2 +1,1 @@\n a\n-- \n"
        );

        // 4. Garbage mid-hunk is still rejected.
        let garbage = "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\nGARBAGE\n c\n";
        preprocess_patch_hunks(garbage, 1, true).expect_err("garbage mid-hunk must fail");
    }

    #[test]
    fn worktree_reads_and_text_output_enforce_cumulative_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut lines = String::new();
        for i in 0..100 {
            lines.push_str(&format!("line-{i:03}-padding\n"));
        }
        assert_eq!(lines.len(), 1700);
        fs::write(dir.path().join("big.txt"), &lines).expect("write big.txt");

        let patch = concat!(
            "diff --git a/big.txt b/big.txt\n",
            "--- a/big.txt\n",
            "+++ b/big.txt\n",
            "@@ -1,3 +1,3 @@\n",
            "-line-000-padding\n",
            "+line-000-UPDATED\n",
            " line-001-padding\n",
            " line-002-padding\n",
        );

        // (a) Budget smaller than worktree file rejects in `load_base` before reading full file.
        let err_base = prepare_patch_with_options_and_budget(
            patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            1000,
        )
        .expect_err("worktree base exceeding budget must fail closed");
        match err_base {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("1000 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid budget error, got DoesNotApply: {msg}");
            }
        }

        // (b) Budget fits the base (~1600 B) but NOT base + patched output (~3200 B):
        // must fail closed BEFORE `diffy::apply` constructs the output.
        let err_out = prepare_patch_with_options_and_budget(
            patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            2000,
        )
        .expect_err("text output exceeding remaining cumulative budget must fail closed");
        match err_out {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("2000 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid budget error, got DoesNotApply: {msg}");
            }
        }

        // (c) Budget covering both base and output succeeds cleanly.
        let prepared = prepare_patch_with_options_and_budget(
            patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            4000,
        )
        .expect("sufficient budget should succeed");
        assert_eq!(prepared.files.len(), 1);
        let content = prepared.files[0].content.as_ref().expect("content");
        assert!(content.starts_with(b"line-000-UPDATED\n"));

        // (d) Streaming regular-file hash matches `Blob::from_content_bytes` across multiple 64 KiB chunks.
        let large_bytes = vec![b'X'; 140 * 1024 + 17];
        fs::write(dir.path().join("stream.bin"), &large_bytes).expect("write stream.bin");
        let root = beneath::open_root(dir.path()).expect("open root");
        let (_mode, streamed_hash) =
            stream_hash_regular_file_beneath(&root, Path::new("stream.bin"))
                .expect("stream hash regular file");
        assert_eq!(
            streamed_hash,
            Blob::from_content_bytes(large_bytes).id,
            "streaming hash must match git blob OID"
        );
    }

    #[test]
    fn pack_delta_chain_preflight_rejects_oversized_ofs_and_ref_delta_bases() {
        use std::io::Write as _;

        fn encode_pack_entry_header(kind: u8, mut size: u64) -> Vec<u8> {
            let mut out = Vec::new();
            let mut byte = ((kind & 0x07) << 4) | ((size & 0x0f) as u8);
            size >>= 4;
            while size > 0 {
                out.push(byte | 0x80);
                byte = (size & 0x7f) as u8;
                size >>= 7;
            }
            out.push(byte);
            out
        }

        fn encode_ofs_distance(mut dist: u64) -> Vec<u8> {
            let mut bytes = vec![(dist & 0x7f) as u8];
            dist >>= 7;
            while dist > 0 {
                dist -= 1;
                bytes.push(0x80 | ((dist & 0x7f) as u8));
                dist >>= 7;
            }
            bytes.reverse();
            bytes
        }

        fn encode_delta_varint(mut val: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut byte = (val & 0x7f) as u8;
                val >>= 7;
                if val > 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if val == 0 {
                    break;
                }
            }
            out
        }

        fn zlib_compress(data: &[u8]) -> Vec<u8> {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).expect("compress");
            enc.finish().expect("finish zlib")
        }

        fn make_insert_delta(base_len: usize, output: &[u8]) -> Vec<u8> {
            assert!(!output.is_empty() && output.len() < 128);
            let mut delta = encode_delta_varint(base_len as u64);
            delta.extend_from_slice(&encode_delta_varint(output.len() as u64));
            delta.push(output.len() as u8);
            delta.extend_from_slice(output);
            delta
        }

        fn finalize_pack(mut pack: Vec<u8>, pack_path: &Path) {
            let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(
                git_internal::hash::HashKind::Sha1,
            );
            hasher.update(&pack);
            let trailer = hasher.finalize_object_hash();
            pack.extend_from_slice(trailer.as_ref());
            fs::write(pack_path, &pack).expect("write packfile");
            let idx_path = pack_path.with_extension("idx");
            libra_core::internal::index_pack::build_index_v2(
                pack_path.to_str().expect("pack utf8"),
                idx_path.to_str().expect("idx utf8"),
            )
            .expect("build v2 idx");
        }

        let _guard = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        let pack_dir = objects_dir.join("pack");
        fs::create_dir_all(&pack_dir).expect("create pack dir");

        let large_base = vec![b'B'; 4096];
        let base_oid = Blob::from_content_bytes(large_base.clone()).id;
        let mid_bytes = b"intermediate-32-byte-delta-blob!".to_vec();
        assert_eq!(mid_bytes.len(), 32);
        let leaf_ofs_bytes = b"tiny-ofs-output\n".to_vec();
        assert_eq!(leaf_ofs_bytes.len(), 16);
        let leaf_ofs_oid = Blob::from_content_bytes(leaf_ofs_bytes.clone()).id;
        let ref_delta_bytes = b"tiny-ref-output\n".to_vec();
        assert_eq!(ref_delta_bytes.len(), 16);
        let ref_delta_oid = Blob::from_content_bytes(ref_delta_bytes.clone()).id;

        // Pack 1: 4096-byte base -> 32-byte OFS_DELTA -> 16-byte OFS_DELTA (2-hop chain).
        let mut pack1 = Vec::new();
        pack1.extend_from_slice(b"PACK");
        pack1.extend_from_slice(&2u32.to_be_bytes());
        pack1.extend_from_slice(&3u32.to_be_bytes());

        let base_off = pack1.len() as u64;
        pack1.extend_from_slice(&encode_pack_entry_header(3, large_base.len() as u64));
        pack1.extend_from_slice(&zlib_compress(&large_base));

        let mid_off = pack1.len() as u64;
        let mid_delta = make_insert_delta(large_base.len(), &mid_bytes);
        pack1.extend_from_slice(&encode_pack_entry_header(6, mid_delta.len() as u64));
        pack1.extend_from_slice(&encode_ofs_distance(mid_off - base_off));
        pack1.extend_from_slice(&zlib_compress(&mid_delta));

        let leaf_off = pack1.len() as u64;
        let leaf_delta = make_insert_delta(mid_bytes.len(), &leaf_ofs_bytes);
        pack1.extend_from_slice(&encode_pack_entry_header(6, leaf_delta.len() as u64));
        pack1.extend_from_slice(&encode_ofs_distance(leaf_off - mid_off));
        pack1.extend_from_slice(&zlib_compress(&leaf_delta));

        finalize_pack(pack1, &pack_dir.join("pack-ofs.pack"));

        // Pack 2: 4096-byte base + 16-byte REF_DELTA referencing `base_oid`.
        let mut pack2 = Vec::new();
        pack2.extend_from_slice(b"PACK");
        pack2.extend_from_slice(&2u32.to_be_bytes());
        pack2.extend_from_slice(&2u32.to_be_bytes());

        pack2.extend_from_slice(&encode_pack_entry_header(3, large_base.len() as u64));
        pack2.extend_from_slice(&zlib_compress(&large_base));

        let ref_delta = make_insert_delta(large_base.len(), &ref_delta_bytes);
        pack2.extend_from_slice(&encode_pack_entry_header(7, ref_delta.len() as u64));
        pack2.extend_from_slice(base_oid.as_ref());
        pack2.extend_from_slice(&zlib_compress(&ref_delta));

        finalize_pack(pack2, &pack_dir.join("pack-ref.pack"));

        let dirs = vec![objects_dir];

        // 1. Both 2-hop OFS_DELTA and REF_DELTA must be REJECTED under a 1024-byte budget
        //    even though their final decoded output is only 16 bytes!
        match preflight_object_chain_within_budget(&dirs, &leaf_ofs_oid, 1024) {
            Err(BoundedBlobError::TooLarge(msg)) => {
                assert!(msg.contains("1024 bytes limit"), "msg={msg}");
            }
            Ok(val) => panic!("expected TooLarge for 2-hop OFS_DELTA, got Ok({val:?})"),
            Err(BoundedBlobError::NotFound(msg) | BoundedBlobError::Other(msg)) => {
                panic!("expected TooLarge, got other error: {msg}")
            }
        }
        match preflight_object_chain_within_budget(&dirs, &ref_delta_oid, 1024) {
            Err(BoundedBlobError::TooLarge(msg)) => {
                assert!(msg.contains("1024 bytes limit"), "msg={msg}");
            }
            Ok(val) => panic!("expected TooLarge for REF_DELTA, got Ok({val:?})"),
            Err(BoundedBlobError::NotFound(msg) | BoundedBlobError::Other(msg)) => {
                panic!("expected TooLarge, got other error: {msg}")
            }
        }

        // 2. Under a 4300-byte budget (covering base + intermediate + active delta streams),
        //    both pass and report the 16-byte target size.
        assert_eq!(
            preflight_object_chain_within_budget(&dirs, &leaf_ofs_oid, 4300)
                .ok()
                .flatten(),
            Some(16)
        );
        assert_eq!(
            preflight_object_chain_within_budget(&dirs, &ref_delta_oid, 4300)
                .ok()
                .flatten(),
            Some(16)
        );

        // 3. Abbreviated packed OID resolution works with zero loose objects.
        let ofs_prefix = &leaf_ofs_oid.to_string()[..7];
        let ref_prefix = &ref_delta_oid.to_string()[..7];
        assert_eq!(
            resolve_object_prefix_in_dirs(&dirs, ofs_prefix).expect("resolve ofs prefix"),
            Some(leaf_ofs_oid)
        );
        assert_eq!(
            resolve_object_prefix_in_dirs(&dirs, ref_prefix).expect("resolve ref prefix"),
            Some(ref_delta_oid)
        );
    }

    #[test]
    fn pack_delta_chain_preflight_caps_cumulative_peak_live_memory() {
        use std::io::Write as _;

        fn encode_pack_entry_header(kind: u8, mut size: u64) -> Vec<u8> {
            let mut out = Vec::new();
            let mut byte = ((kind & 0x07) << 4) | ((size & 0x0f) as u8);
            size >>= 4;
            while size > 0 {
                out.push(byte | 0x80);
                byte = (size & 0x7f) as u8;
                size >>= 7;
            }
            out.push(byte);
            out
        }

        fn encode_ofs_distance(mut dist: u64) -> Vec<u8> {
            let mut bytes = vec![(dist & 0x7f) as u8];
            dist >>= 7;
            while dist > 0 {
                dist -= 1;
                bytes.push(0x80 | ((dist & 0x7f) as u8));
                dist >>= 7;
            }
            bytes.reverse();
            bytes
        }

        fn encode_delta_varint(mut val: u64) -> Vec<u8> {
            let mut out = Vec::new();
            loop {
                let mut byte = (val & 0x7f) as u8;
                val >>= 7;
                if val > 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if val == 0 {
                    break;
                }
            }
            out
        }

        fn make_chunked_insert_delta(base_len: usize, output: &[u8]) -> Vec<u8> {
            let mut delta = encode_delta_varint(base_len as u64);
            delta.extend_from_slice(&encode_delta_varint(output.len() as u64));
            for chunk in output.chunks(127) {
                delta.push(chunk.len() as u8);
                delta.extend_from_slice(chunk);
            }
            delta
        }

        fn zlib_compress(data: &[u8]) -> Vec<u8> {
            let mut enc =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(data).expect("compress");
            enc.finish().expect("finish zlib")
        }

        let _guard = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        let pack_dir = objects_dir.join("pack");
        fs::create_dir_all(&pack_dir).expect("create pack dir");

        // Build a 4-hop OFS_DELTA chain where EVERY individual base, delta stream,
        // and intermediate/final blob is <= 310 bytes (well under 1024 B), while
        // cumulative live memory (4 * ~307 B deltas + 300 B base + 300 B result ≈ 1828 B)
        // exceeds the 1024-byte budget.
        let base_blob = vec![b'0'; 300];
        let hop_blobs: Vec<Vec<u8>> = (1u8..=4).map(|i| vec![b'0' + i; 300]).collect();
        let leaf_oid = Blob::from_content_bytes(hop_blobs[3].clone()).id;

        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&5u32.to_be_bytes());

        let mut prev_off = pack.len() as u64;
        pack.extend_from_slice(&encode_pack_entry_header(3, base_blob.len() as u64));
        pack.extend_from_slice(&zlib_compress(&base_blob));

        for hop in &hop_blobs {
            let cur_off = pack.len() as u64;
            let delta = make_chunked_insert_delta(300, hop);
            assert!(
                delta.len() < 320,
                "each single delta stream must be well under 1024 B"
            );
            pack.extend_from_slice(&encode_pack_entry_header(6, delta.len() as u64));
            pack.extend_from_slice(&encode_ofs_distance(cur_off - prev_off));
            pack.extend_from_slice(&zlib_compress(&delta));
            prev_off = cur_off;
        }

        let mut hasher =
            git_internal::utils::HashAlgorithm::new_for_kind(git_internal::hash::HashKind::Sha1);
        hasher.update(&pack);
        let trailer = hasher.finalize_object_hash();
        pack.extend_from_slice(trailer.as_ref());

        let pack_path = pack_dir.join("pack-multihop.pack");
        fs::write(&pack_path, &pack).expect("write multihop pack");
        let idx_path = pack_path.with_extension("idx");
        libra_core::internal::index_pack::build_index_v2(
            pack_path.to_str().expect("pack utf8"),
            idx_path.to_str().expect("idx utf8"),
        )
        .expect("build v2 idx");

        let dirs = vec![objects_dir];
        match preflight_object_chain_within_budget(&dirs, &leaf_oid, 1024) {
            Err(BoundedBlobError::TooLarge(msg)) => {
                assert!(msg.contains("1024 bytes limit"), "msg={msg}");
            }
            Ok(val) => panic!("expected TooLarge for cumulative delta chain, got Ok({val:?})"),
            Err(BoundedBlobError::NotFound(msg) | BoundedBlobError::Other(msg)) => {
                panic!("expected TooLarge, got other error: {msg}")
            }
        }
        assert_eq!(
            preflight_object_chain_within_budget(&dirs, &leaf_oid, 2048)
                .ok()
                .flatten(),
            Some(300)
        );
    }

    #[test]
    fn chained_sections_on_same_file_enforce_peak_live_budget_without_cloning() {
        let dir = tempfile::tempdir().expect("tempdir");
        // 50 lines * 16 bytes = 800 bytes.
        let mut lines = String::new();
        for i in 0..50 {
            lines.push_str(&format!("row-{i:02}-payload!\n"));
        }
        assert_eq!(lines.len(), 800);
        fs::write(dir.path().join("chain.txt"), &lines).expect("write chain.txt");

        let two_section_patch = concat!(
            "diff --git a/chain.txt b/chain.txt\n",
            "--- a/chain.txt\n",
            "+++ b/chain.txt\n",
            "@@ -1,3 +1,3 @@\n",
            "-row-00-payload!\n",
            "+row-00-FIRST!!\n",
            " row-01-payload!\n",
            " row-02-payload!\n",
            "diff --git a/chain.txt b/chain.txt\n",
            "--- a/chain.txt\n",
            "+++ b/chain.txt\n",
            "@@ -1,3 +1,3 @@\n",
            "-row-00-FIRST!!\n",
            "+row-00-SECOND!\n",
            " row-01-payload!\n",
            " row-02-payload!\n",
        );

        // Section 1 uses decoded=800, retained=800 (1600 <= 2000).
        // Section 2 borrows results["chain.txt"] (0 clone) and needs 800 B for the new
        // output while old_result (800 B) is still live: 800 + 800 + 800 = 2400 > 2000 -> reject!
        let err = prepare_patch_with_options_and_budget(
            two_section_patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            2000,
        )
        .expect_err("second chained edit exceeding peak live budget must fail closed");
        match err {
            PatchPreparationError::Invalid(msg) => {
                assert!(msg.contains("2000 bytes limit"), "msg={msg}");
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("expected Invalid budget error, got DoesNotApply: {msg}");
            }
        }

        // With 2500 B budget, even a 3-section chain on the same 800 B file succeeds
        // because prior results are borrowed (zero unbudgeted clones) and peak stays 2400 B.
        let three_section_patch = format!(
            "{two_section_patch}\
             diff --git a/chain.txt b/chain.txt\n\
             --- a/chain.txt\n\
             +++ b/chain.txt\n\
             @@ -1,3 +1,3 @@\n\
             -row-00-SECOND!\n\
             +row-00-THIRD!!\n\
             \x20row-01-payload!\n\
             \x20row-02-payload!\n"
        );
        let prepared = prepare_patch_with_options_and_budget(
            &three_section_patch,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            None,
            None,
            2500,
        )
        .expect("chained edits within peak live budget should succeed without cloning");
        let content = prepared.files[0].content.as_ref().expect("content");
        assert!(content.starts_with(b"row-00-THIRD!!\n"));
    }

    #[test]
    fn prefix_resolution_propagates_corrupt_pack_index_and_loose_errors() {
        use std::io::Write as _;

        let _guard = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        let payload = b"loose blob for corrupt idx prefix test\n".to_vec();
        let blob = Blob::from_content_bytes(payload.clone());
        let hex = blob.id.to_string();
        let prefix = &hex[..7];

        // Store valid loose blob.
        let fanout_dir = objects_dir.join(&hex[..2]);
        fs::create_dir_all(&fanout_dir).expect("create fanout");
        let mut raw = format!("blob {}\0", payload.len()).into_bytes();
        raw.extend_from_slice(&payload);
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw).expect("compress loose");
        fs::write(fanout_dir.join(&hex[2..]), enc.finish().expect("finish")).expect("write loose");

        let dirs = vec![objects_dir.clone()];
        assert_eq!(
            resolve_object_prefix_in_dirs(&dirs, prefix).expect("clean loose resolution"),
            Some(blob.id)
        );

        // Place a truncated/corrupt .idx file in objects/pack/: prefix resolution MUST
        // fail closed with Err instead of falsely returning the loose blob as unique.
        let pack_dir = objects_dir.join("pack");
        fs::create_dir_all(&pack_dir).expect("create pack dir");
        let corrupt_idx = pack_dir.join("pack-corrupt.idx");
        fs::write(&corrupt_idx, b"\xfftOc\x00\x00\x00\x02short").expect("write corrupt idx");
        let err = resolve_object_prefix_in_dirs(&dirs, prefix)
            .expect_err("corrupt .idx must fail closed instead of resolving loose blob");
        assert!(
            err.contains("pack index"),
            "unexpected error for corrupt .idx: {err}"
        );

        // Also test a v2 .idx with valid header + fanout claiming 1 object in a DIFFERENT
        // bucket, but truncated before the hash table: must still fail closed!
        let mut truncated_v2 = Vec::new();
        truncated_v2.extend_from_slice(b"\xfftOc");
        truncated_v2.extend_from_slice(&2u32.to_be_bytes());
        let other_bucket = blob.id.as_ref()[0].wrapping_add(1);
        for i in 0..256u16 {
            let count: u32 = if i >= u16::from(other_bucket) { 1 } else { 0 };
            truncated_v2.extend_from_slice(&count.to_be_bytes());
        }
        fs::write(&corrupt_idx, &truncated_v2).expect("write truncated v2 idx");
        let err2 = resolve_object_prefix_in_dirs(&dirs, prefix)
            .expect_err("truncated v2 .idx must fail closed even when target bucket is empty");
        assert!(
            err2.contains("truncated pack index"),
            "unexpected error for truncated v2 .idx: {err2}"
        );

        // Also test a dangling .idx symlink whose metadata() lookup fails:
        // list_pack_indexes MUST propagate the error instead of skipping it via Path::is_file().
        #[cfg(unix)]
        {
            fs::remove_file(&corrupt_idx).expect("remove corrupt idx");
            let broken_idx = pack_dir.join("pack-broken.idx");
            std::os::unix::fs::symlink(pack_dir.join("nonexistent-target.idx"), &broken_idx)
                .expect("create broken idx symlink");
            let err3 = resolve_object_prefix_in_dirs(&dirs, prefix)
                .expect_err("broken .idx symlink must fail closed during metadata lookup");
            assert!(
                err3.contains("cannot scan pack directory"),
                "unexpected error for broken .idx symlink: {err3}"
            );
        }
    }

    #[test]
    fn prepare_patch_opts_propagates_resolver_error_as_invalid() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("f.txt"), b"diverged\n").expect("write file");
        let patch = "diff --git a/f.txt b/f.txt\n\
index 1111111..2222222 100644\n\
--- a/f.txt\n\
+++ b/f.txt\n\
@@ -1 +1 @@\n\
-base\n\
+theirs\n";
        let failing_resolver = |_oid: &str| -> Result<Option<Vec<u8>>, String> {
            Err("cannot scan pack directory: corrupt idx".to_string())
        };
        let err = prepare_patch_opts(
            patch,
            1,
            dir.path(),
            Some(&failing_resolver as BaseBlobResolver<'_>),
        )
        .expect_err("resolver scan failure must abort preparation");
        match err {
            PatchPreparationError::Invalid(msg) => {
                assert!(
                    msg.contains("corrupt idx"),
                    "expected resolver error message, got: {msg}"
                );
            }
            PatchPreparationError::DoesNotApply(msg) => {
                panic!("resolver scan failure must be Invalid (not DoesNotApply): {msg}");
            }
        }
    }

    #[test]
    fn preprocess_pipeline_quoted_svn_recount_whitespace_fix_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("dest/sub")).expect("mkdir");
        fs::write(dir.path().join("dest/sub/file1"), "ctx   \nold\n").expect("write file1");
        fs::write(dir.path().join("dest/sub/empty.txt"), "").expect("write empty");

        // Combines: quoted-prefix + wrong hunk counts (recount) + whitespace fix +
        // verified SVN empty deletion + directory projection.
        let patch = concat!(
            "diff --git \"a/\"sub/file1 \"b/\"sub/file1\n",
            "--- \"a/\"sub/file1\n",
            "+++ \"b/\"sub/file1\n",
            "@@ -1,99 +1,99 @@\n",
            " ctx   \n",
            "-old\n",
            "+ \tfixed   \n",
            "+   \n",
            "diff --git \"a/\"sub/empty.txt \"b/\"sub/empty.txt\n",
            "deleted file mode 100644\n",
            "--- \"a/\"sub/empty.txt\n",
            "+++ /dev/null\n",
            "@@ +1 0,0 @@\n",
        );

        let preprocessed = preprocess_patch_pipeline(patch, 1, true, WhitespaceMode::Fix)
            .expect("shared pipeline should preprocess quoted+svn+recount+whitespace");
        let targets = patch_targets_with_directory(&preprocessed, 1, Some("dest"))
            .expect("targets should project under dest");
        assert_eq!(
            targets,
            vec![
                "dest/sub/file1".to_string(),
                "dest/sub/empty.txt".to_string()
            ]
        );

        let prepared = prepare_patch_with_context_and_budget(
            &preprocessed,
            1,
            dir.path(),
            BaseResolverMode::None,
            false,
            Some("dest"),
            None,
            None,
            WhitespaceMode::Fix,
            MAX_TOTAL_PATCH_DECODED_BYTES,
        )
        .expect("prepare should succeed");
        prepared.write().expect("write should succeed");

        assert_eq!(
            fs::read_to_string(dir.path().join("dest/sub/file1")).expect("read file1"),
            "ctx   \n\tfixed\n"
        );
        assert!(!dir.path().join("dest/sub/empty.txt").exists());
    }

    #[test]
    fn apply_context_zero_bounded_and_rejects_bad_delete_or_oob() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("f.txt"), "X\nY\nZ\nOLD\nA\nB\nC\n").expect("write");

        // 1. Drifted outer context + matching deleted line succeeds under -C0.
        let matching = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,7 +1,7 @@\n",
            " 1\n",
            " 2\n",
            " 3\n",
            "-OLD\n",
            "+NEW\n",
            " 5\n",
            " 6\n",
            " 7\n",
        );
        let prepared = prepare_patch_for_am(
            matching,
            1,
            dir.path(),
            None,
            None,
            Some(0),
            WhitespaceMode::Default,
        )
        .expect("-C0 should match deleted line with zero outer context");
        prepared.write().expect("write");
        assert_eq!(
            fs::read_to_string(dir.path().join("f.txt")).expect("read"),
            "X\nY\nZ\nNEW\nA\nB\nC\n"
        );

        // 2. Mismatched deleted line MUST still fail under -C0.
        let bad_delete = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1,3 +1,3 @@\n",
            " 1\n",
            "-MISSING\n",
            "+NEW\n",
            " 3\n",
        );
        assert!(matches!(
            prepare_patch_for_am(
                bad_delete,
                1,
                dir.path(),
                None,
                None,
                Some(0),
                WhitespaceMode::Default,
            ),
            Err(PatchPreparationError::DoesNotApply(_))
        ));

        // 3. Out-of-bounds pure insertion MUST fail under -C0.
        let oob_insert = concat!(
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -50,2 +50,3 @@\n",
            " x\n",
            "+INS\n",
            " y\n",
        );
        assert!(matches!(
            prepare_patch_for_am(
                oob_insert,
                1,
                dir.path(),
                None,
                None,
                Some(0),
                WhitespaceMode::Default,
            ),
            Err(PatchPreparationError::DoesNotApply(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_file_bounded_rejects_fifo_and_oversized() {
        use std::ffi::CString;

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("pipe.patch");
        let c_path = CString::new(fifo.to_str().expect("utf8")).expect("cstring");
        // SAFETY: `c_path` is a valid NUL-terminated path for mkfifo.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo should succeed");

        let fifo_err = read_regular_file_bounded(fifo.to_str().expect("utf8"), 1024)
            .expect_err("FIFO must be rejected without blocking");
        assert!(
            matches!(fifo_err, BoundedFileReadError::NotRegularFile(_)),
            "expected NotRegularFile, got {fifo_err:?}"
        );

        let big = dir.path().join("big.patch");
        fs::write(&big, vec![b'a'; 128]).expect("write big");
        let size_err = read_regular_file_bounded(big.to_str().expect("utf8"), 64)
            .expect_err("oversized file must be rejected");
        assert!(
            matches!(size_err, BoundedFileReadError::TooLarge),
            "expected TooLarge, got {size_err:?}"
        );
    }

    #[test]
    fn prepared_patch_write_rolls_back_earlier_targets_on_mid_write_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("del.txt"), "original del\n").expect("write del");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                dir.path().join("del.txt"),
                fs::Permissions::from_mode(0o755),
            )
            .expect("chmod del");
        }
        fs::write(dir.path().join("mod.txt"), "original mod\n").expect("write mod");
        fs::write(dir.path().join("fail.txt"), "original fail\n").expect("write fail");

        let patch = concat!(
            "diff --git a/del.txt b/del.txt\n",
            "deleted file mode 100755\n",
            "--- a/del.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-original del\n",
            "diff --git a/mod.txt b/mod.txt\n",
            "--- a/mod.txt\n",
            "+++ b/mod.txt\n",
            "@@ -1 +1 @@\n",
            "-original mod\n",
            "+modified mod\n",
            "diff --git a/newdir/created.txt b/newdir/created.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/newdir/created.txt\n",
            "@@ -0,0 +1 @@\n",
            "+brand new\n",
            "diff --git a/fail.txt b/fail.txt\n",
            "--- a/fail.txt\n",
            "+++ b/fail.txt\n",
            "@@ -1 +1 @@\n",
            "-original fail\n",
            "+modified fail\n",
        );

        let prepared = prepare_patch(patch, 1, dir.path()).expect("prepare multi-file patch");

        // Inject a mid-write failure on the final target after preparation
        // succeeded by turning `fail.txt` into a directory before `write()`.
        fs::remove_file(dir.path().join("fail.txt")).expect("remove fail.txt");
        fs::create_dir(dir.path().join("fail.txt")).expect("replace fail.txt with dir");

        let err = prepared
            .write()
            .expect_err("write must fail when final target became a directory");
        assert!(
            err.contains("fail.txt"),
            "expected failure to mention fail.txt, got: {err}"
        );

        // Every earlier mutation (deletion, modification, newly created file &
        // parent directory) must have been rolled back cleanly.
        assert_eq!(
            fs::read_to_string(dir.path().join("del.txt")).expect("del.txt restored"),
            "original del\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::symlink_metadata(dir.path().join("del.txt"))
                    .expect("stat del.txt")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("mod.txt")).expect("mod.txt restored"),
            "original mod\n"
        );
        assert!(
            !dir.path().join("newdir/created.txt").exists(),
            "newly created file must be removed on rollback"
        );
        assert!(
            !dir.path().join("newdir").exists(),
            "newly created empty parent directory must be removed on rollback"
        );
        assert!(
            dir.path().join("fail.txt").is_dir(),
            "injected directory target must remain untouched"
        );

        // Also verify file-to-directory (`delete a`, `add a/b.txt`) rollback
        // when a later target fails.
        let dir2 = tempfile::tempdir().expect("tempdir2");
        fs::write(dir2.path().join("a"), "file-a\n").expect("write a");
        fs::write(dir2.path().join("z.txt"), "orig-z\n").expect("write z");
        let f2d_patch = concat!(
            "diff --git a/a b/a\n",
            "deleted file mode 100644\n",
            "--- a/a\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-file-a\n",
            "diff --git a/a/b.txt b/a/b.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/a/b.txt\n",
            "@@ -0,0 +1 @@\n",
            "+child\n",
            "diff --git a/z.txt b/z.txt\n",
            "--- a/z.txt\n",
            "+++ b/z.txt\n",
            "@@ -1 +1 @@\n",
            "-orig-z\n",
            "+new-z\n",
        );
        let prepared2 = prepare_patch(f2d_patch, 1, dir2.path()).expect("prepare f2d patch");
        fs::remove_file(dir2.path().join("z.txt")).expect("remove z");
        fs::create_dir(dir2.path().join("z.txt")).expect("replace z with dir");
        prepared2
            .write()
            .expect_err("write must fail on z.txt directory");
        assert!(
            dir2.path().join("a").is_file(),
            "regular file 'a' must be restored after undoing 'a/b.txt'"
        );
        assert_eq!(
            fs::read_to_string(dir2.path().join("a")).expect("read restored a"),
            "file-a\n"
        );

        // Also verify nested deleted file (`delete nested/sub/gone.txt`) rollback
        // AND colliding directory-to-file (`delete d/child.txt`, `add d`) rollback
        // when a later target fails: pruned directories and files must be restored
        // cleanly with original modes preserved.
        let dir3 = tempfile::tempdir().expect("tempdir3");
        fs::create_dir_all(dir3.path().join("nested/sub")).expect("create nested/sub");
        fs::write(dir3.path().join("nested/sub/gone.txt"), "nested-data\n").expect("write gone");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                dir3.path().join("nested/sub"),
                fs::Permissions::from_mode(0o700),
            )
            .expect("chmod nested/sub");
        }
        fs::write(dir3.path().join("z.txt"), "orig-z\n").expect("write z3");
        let nested_del_patch = concat!(
            "diff --git a/nested/sub/gone.txt b/nested/sub/gone.txt\n",
            "deleted file mode 100644\n",
            "--- a/nested/sub/gone.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-nested-data\n",
            "diff --git a/z.txt b/z.txt\n",
            "--- a/z.txt\n",
            "+++ b/z.txt\n",
            "@@ -1 +1 @@\n",
            "-orig-z\n",
            "+new-z\n",
        );
        let prepared3 =
            prepare_patch(nested_del_patch, 1, dir3.path()).expect("prepare nested del patch");
        fs::remove_file(dir3.path().join("z.txt")).expect("remove z3");
        fs::create_dir(dir3.path().join("z.txt")).expect("replace z3 with dir");
        prepared3
            .write()
            .expect_err("write must fail on z.txt directory");
        assert_eq!(
            fs::read_to_string(dir3.path().join("nested/sub/gone.txt"))
                .expect("read nested/sub/gone.txt"),
            "nested-data\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::symlink_metadata(dir3.path().join("nested/sub"))
                    .expect("stat nested/sub")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        // Colliding directory-to-file (`delete d/child.txt`, `add d`) rollback
        // when a subsequent target fails.
        let dir4 = tempfile::tempdir().expect("tempdir4");
        fs::create_dir_all(dir4.path().join("d")).expect("create d");
        fs::write(dir4.path().join("d/child.txt"), "child-data\n").expect("write child");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir4.path().join("d"), fs::Permissions::from_mode(0o700))
                .expect("chmod d");
        }
        fs::create_dir(dir4.path().join("z.txt")).expect("create failing z.txt dir");
        let prepared4 = PreparedPatch {
            workdir: dir4.path().to_path_buf(),
            files: vec![
                PreparedFile {
                    target: "d/child.txt".to_string(),
                    content: None,
                    permissions: None,
                    mode: None,
                    mode_only: false,
                    is_binary: false,
                },
                PreparedFile {
                    target: "d".to_string(),
                    content: Some(b"now-a-file\n".to_vec()),
                    permissions: None,
                    mode: Some(0o100644),
                    mode_only: false,
                    is_binary: false,
                },
                PreparedFile {
                    target: "z.txt".to_string(),
                    content: Some(b"new-z\n".to_vec()),
                    permissions: None,
                    mode: Some(0o100644),
                    mode_only: false,
                    is_binary: false,
                },
            ],
            conflicted: Vec::new(),
            clean_merges: Vec::new(),
            conflict_sides: HashMap::new(),
            whitespace_warnings: Vec::new(),
        };
        prepared4
            .write()
            .expect_err("write must fail on z.txt directory");
        assert!(
            dir4.path().join("d").is_dir(),
            "directory 'd' must be restored after undoing file 'd'"
        );
        assert_eq!(
            fs::read_to_string(dir4.path().join("d/child.txt")).expect("read d/child.txt"),
            "child-data\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::symlink_metadata(dir4.path().join("d"))
                    .expect("stat d")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn gaw08_c_style_quoted_path_unescaping_and_validation() {
        // 3-digit octal UTF-8 sequences (`ü` = 0xC3 0xBC = \303\274).
        assert_eq!(
            unquote_header_path("\"a/s\\303\\274b/a/b/file\"").expect("octal utf8"),
            "a/süb/a/b/file"
        );
        // All single-character Git C-style escapes.
        assert_eq!(
            unquote_header_path("\"a/\\a\\b\\f\\n\\r\\t\\v\\\\\\\"end\"").expect("all C escapes"),
            "a/\x07\x08\x0c\n\r\t\x0b\\\"end"
        );
        // `diff --git` with escaped quotes, spaces, and octal UTF-8 on both sides.
        let (left, right) = unquote_diff_git_header_sides(
            "\"a/say \\\"hi\\\" s\\303\\274b\" \"b/say \\\"hi\\\" s\\303\\274b\"",
        )
        .expect("diff --git escaped sides");
        assert_eq!(left, "a/say \"hi\" süb");
        assert_eq!(right, "b/say \"hi\" süb");

        // Reject NUL, truncated octal, out-of-range octal, unknown escape, invalid UTF-8, unclosed/empty.
        for bad in [
            "\"a/\\000bad\"",
            "\"a/\\30\"",
            "\"a/\\3\"",
            "\"a/\\400\"",
            "\"a/\\q\"",
            "\"a/\\377\"",
            "\"a/\\303\"",
            "\"a/unclosed",
            "\"\"",
            "\"a/foo\\\"",
        ] {
            assert!(
                unquote_header_path(bad).is_err(),
                "expected malformed quoted path {bad:?} to be rejected"
            );
        }

        // CR/LF header injection is rejected by `normalize_section_quoted_prefixes`.
        let crlf_injection = "--- \"a/foo\\n+++ b/evil\"\n+++ \"b/bar\"\n@@ -1 +1 @@\n-old\n+new\n";
        assert!(
            normalize_section_quoted_prefixes(crlf_injection).is_err(),
            "CR/LF control bytes in header path must be rejected"
        );

        // Paths with escaped quotes or tabs stay C-quoted idempotently across double normalization.
        let quoted_section = concat!(
            "diff --git \"a/say\\\"hi\\\".txt\" \"b/say\\\"hi\\\".txt\"\n",
            "--- \"a/say\\\"hi\\\".txt\"\n",
            "+++ \"b/say\\\"hi\\\".txt\"\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
        );
        let once = normalize_section_quoted_prefixes(quoted_section).expect("first pass");
        let twice = normalize_section_quoted_prefixes(once.as_ref()).expect("second pass");
        assert_eq!(once.as_ref(), twice.as_ref());
        let mut budget = PatchMemoryBudget::new(MAX_TOTAL_PATCH_DECODED_BYTES);
        let headers = parse_section_headers_metadata(twice.as_ref(), 1, &mut budget)
            .expect("headers parse after double normalization");
        assert_eq!(headers.git_old.as_deref(), Some("say\"hi\".txt"));
        assert_eq!(headers.git_new.as_deref(), Some("say\"hi\".txt"));
    }
}
