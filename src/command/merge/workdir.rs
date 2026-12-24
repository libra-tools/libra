//! Merge worktree writes: file/symlink materialization, path-clearing and
//! untracked-conflict fences shared by the tree-arbitration drivers.
#![allow(unused_imports)]
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

// Preserve the existing command::merge type path for downstream callers.
#[allow(unused_imports)]
pub(crate) use autostash::StoppedMerge;
pub(crate) use autostash::{
    MergeAutostash, conclude_merge_after_commit, conclude_stopped_merge, snapshot_stopped_merge,
};
use autostash::{
    preflight_held_autostash, prepare_merge_autostash, resolve_pending_autostash,
    resolve_pending_autostash_with, store_pending_autostash, verify_autostash_ownership,
};
use clap::{Parser, ValueEnum};
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            blob::Blob,
            commit::Commit,
            signature::{Signature, SignatureType},
            tree::{Tree, TreeItemMode},
        },
    },
};
use serde::{Deserialize, Serialize};
pub(crate) use state::{
    MergeState, merge_in_progress, merge_state_for_pseudo_refs, merge_state_gc_oids,
};

use super::{
    get_target_commit, load_object, load_object_raw, rename_detect, reset,
    restore::{self, RestoreArgs},
    save_object, status, switch, *,
};
use crate::{
    command::{
        commit::{CleanupMode, cleanup_commit_message, parse_cleanup_mode},
        editor,
    },
    common_utils::{format_commit_msg, parse_commit_msg},
    info_println,
    internal::{
        branch::{Branch, BranchStoreError},
        config::ConfigKv,
        db::get_db_conn_instance,
        head::Head,
        merge_base,
        reflog::{ReflogAction, ReflogContext, with_reflog},
        repo_hooks::{
            RepoHook, replay_repo_hook_output, run_advisory_repo_hook, run_repo_hook_with_io,
        },
        tree_plumbing,
    },
    utils::{
        attributes::{self, AttributeState},
        error::{CliError, CliResult, StableErrorCode},
        index_path,
        object_ext::TreeExt,
        output::{OutputConfig, emit_json_data},
        path, path_case, util, worktree,
    },
};

pub(crate) async fn write_workdir_entry(
    workdir: &Path,
    relative: &Path,
    mode: TreeItemMode,
    content: &[u8],
) -> Result<(), String> {
    let guard_key = libra_core::utils::path_ntfs::relative_path_to_slash_key(relative);
    libra_core::utils::path_ntfs::guard_single_worktree_path(workdir, &guard_key)
        .await
        .map_err(|err| err.to_string())?;
    if mode == TreeItemMode::Link {
        return write_workdir_symlink(workdir, relative, content);
    }
    let executable = mode == TreeItemMode::BlobExecutable;
    if crate::utils::lfs::parse_pointer_data(content).is_none() {
        return write_workdir_file_with_mode(workdir, relative, content, executable);
    }
    let file_path = prepare_workdir_file_target(workdir, relative)?;
    crate::utils::lfs_smudge::write_worktree_entry(&file_path, content, executable).await
}

pub(crate) fn write_workdir_symlink(
    workdir: &Path,
    relative: &Path,
    content: &[u8],
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        refuse_symlink_components(workdir, relative)?;
        let full = workdir.join(relative);
        if let Some(parent) = full.parent() {
            // Same ancestor rule as the file writer: an ignored file standing
            // where a directory must go is replaced (Codex R10).
            clear_ancestor_files(workdir, relative)?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
        clear_write_target(&full)?;
        std::os::unix::fs::symlink(OsStr::from_bytes(content), &full).map_err(|error| {
            format!(
                "failed to create the symbolic link {}: {error}",
                full.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        write_workdir_file(workdir, relative, content)
    }
}

pub(crate) fn worktree_paths_to_write(
    merged_items: &HashMap<PathBuf, MergeTreeEntry>,
) -> Vec<PathBuf> {
    merged_items
        .iter()
        .filter(|(_, entry)| entry.mode != TreeItemMode::Commit)
        .map(|(path, _)| path.clone())
        .collect()
}

pub(crate) fn ensure_no_untracked_conflicts(
    current_index: &Index,
    paths: &[PathBuf],
    gitlink_paths: &[PathBuf],
) -> Result<(), PullMergeError> {
    let untracked_paths =
        worktree::untracked_workdir_paths(current_index).map_err(PullMergeError::IndexLoad)?;
    let workdir = util::try_working_dir()
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    let ignore_case = path_case::effective_ignore_case_for_dir_sync(&workdir)
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    for untracked in &untracked_paths {
        for path in paths {
            let same = worktree::paths_equal_with_ignore_case(untracked, path, ignore_case);
            let nested = if ignore_case {
                !same && path_case::path_starts_with_casefold(untracked, path)
            } else {
                untracked != path && untracked.starts_with(path)
            };
            if nested {
                return Err(PullMergeError::UntrackedDirectoryOverwrite {
                    dir: path.display().to_string(),
                });
            }
            if worktree::paths_conflict_with_ignore_case(untracked, path, ignore_case) {
                return Err(PullMergeError::UntrackedOverwrite {
                    path: untracked.display().to_string(),
                });
            }
        }
        // A gitlink is matched on the EXACT path only. Libra writes no content
        // inside a submodule, so untracked files UNDER it are the submodule's
        // own checkout and are not overwritten — but a plain file or symlink
        // sitting exactly there WOULD be replaced by the directory placeholder
        // `restore` creates for a `160000` entry (ADR-MG-01).
        for path in gitlink_paths {
            if worktree::paths_equal_with_ignore_case(untracked, path, ignore_case) {
                return Err(PullMergeError::UntrackedOverwrite {
                    path: untracked.display().to_string(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn write_workdir_file(
    workdir: &Path,
    relative: &Path,
    content: &[u8],
) -> Result<(), String> {
    write_workdir_file_with_mode(workdir, relative, content, false)
}

pub(crate) fn write_workdir_file_with_mode(
    workdir: &Path,
    relative: &Path,
    content: &[u8],
    executable: bool,
) -> Result<(), String> {
    let file_path = prepare_workdir_file_target(workdir, relative)?;
    crate::utils::worktree_blob::write_worktree_blob(&file_path, content, executable)
        .map_err(|error| format!("failed to write {}: {error}", file_path.display()))
}

fn prepare_workdir_file_target(workdir: &Path, relative: &Path) -> Result<PathBuf, String> {
    let file_path = workdir.join(relative);
    if let Some(parent) = file_path.parent() {
        // Check before clearing or creating anything: `create_dir_all` follows
        // an existing directory symlink/junction and would create `parent`
        // outside the worktree before the post-check below can refuse it.
        refuse_symlink_components(workdir, relative)?;
        clear_ancestor_files(workdir, relative)?;
        fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        // Re-check after creation to close any race with a newly planted link.
        refuse_symlink_components(workdir, relative)?;
    }
    clear_write_target(&file_path)?;
    Ok(file_path)
}

pub(crate) fn clear_ancestor_files(workdir: &Path, relative: &Path) -> Result<(), String> {
    let mut ancestors: Vec<&Path> = relative.ancestors().skip(1).collect();
    ancestors.reverse();
    for ancestor in ancestors {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let full = workdir.join(ancestor);
        match fs::symlink_metadata(&full) {
            Ok(meta)
                if !meta.is_dir()
                    && !meta.file_type().is_symlink()
                    && !crate::utils::worktree_blob::metadata_is_directory_reparse(&meta) =>
            {
                crate::utils::worktree_blob::remove_worktree_entry(&full).map_err(|error| {
                    format!(
                        "failed to replace the file {} with a directory: {error}",
                        ancestor.display()
                    )
                })?;
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn clear_write_target(full: &Path) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(full) else {
        return Ok(());
    };
    if meta.file_type().is_symlink()
        || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
    {
        return crate::utils::worktree_blob::remove_worktree_entry(full).map_err(|error| {
            format!(
                "failed to replace symbolic link {}: {error}",
                full.display()
            )
        });
    }
    if meta.is_dir() {
        return remove_empty_dir_tree(full).map_err(|error| {
            format!(
                "failed to replace directory {} with a file: {error}",
                full.display()
            )
        });
    }
    // A regular file is UNLINKED, never truncated in place: Git replaces the
    // directory entry (verified — after `git merge` rewrites a tracked file
    // its inode changes and a hard-linked alias elsewhere keeps the old
    // content and mode), so writing through the old inode would corrupt such
    // an alias and keep stale permissions.
    crate::utils::atomic_write::remove_file_allow_readonly(full)
        .map_err(|error| format!("failed to replace {}: {error}", full.display()))
}

pub(crate) fn refuse_symlink_components(workdir: &Path, relative: &Path) -> Result<(), String> {
    let mut current = relative.parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() {
            break;
        }
        if fs::symlink_metadata(workdir.join(dir)).is_ok_and(|meta| {
            meta.file_type().is_symlink()
                || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
        }) {
            return Err(format!(
                "refusing to write '{}' through the symbolic link '{}'",
                relative.display(),
                dir.display()
            ));
        }
        current = dir.parent();
    }
    Ok(())
}

pub(crate) fn refuse_symlink_traversal(
    workdir: &Path,
    writes: &[PathBuf],
    removals: &[PathBuf],
) -> Result<(), PullMergeError> {
    let removed: HashSet<&PathBuf> = removals.iter().collect();
    let mut cleared: HashSet<PathBuf> = HashSet::new();
    for path in writes.iter().chain(removals) {
        let mut current = path.parent();
        while let Some(dir) = current {
            if dir.as_os_str().is_empty() || cleared.contains(dir) {
                break;
            }
            if !removed.contains(&dir.to_path_buf())
                && fs::symlink_metadata(workdir.join(dir)).is_ok_and(|meta| {
                    meta.file_type().is_symlink()
                        || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
                })
            {
                return Err(PullMergeError::WorkdirReset(format!(
                    "refusing to touch '{}' through the symbolic link '{}'",
                    path.display(),
                    dir.display()
                )));
            }
            cleared.insert(dir.to_path_buf());
            current = dir.parent();
        }
    }
    // A path the merge writes as a FILE while the working tree has a directory
    // there (MG-04: `foo/` giving way back to the file `foo`) is taken over
    // only when nothing but this merge's own removals lives inside it —
    // checked here, before the first mutation, instead of failing mid-write.
    for path in writes {
        let full = workdir.join(path);
        if !fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        if let Some(blocker) = directory_content_outside(&full, workdir, &removed)? {
            return Err(PullMergeError::WorkdirReset(format!(
                "refusing to replace directory '{}' with a file: '{}' is in the way",
                crate::utils::index_path::normalize(&path.to_string_lossy()).into_owned(),
                crate::utils::index_path::normalize(&blocker.to_string_lossy()).into_owned()
            )));
        }
    }
    Ok(())
}

pub(crate) fn directory_content_outside(
    dir: &Path,
    workdir: &Path,
    removed: &HashSet<&PathBuf>,
) -> Result<Option<PathBuf>, PullMergeError> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = fs::read_dir(&current).map_err(|error| {
            PullMergeError::WorkdirReset(format!(
                "failed to inspect {}: {error}",
                current.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                PullMergeError::WorkdirReset(format!(
                    "failed to inspect {}: {error}",
                    current.display()
                ))
            })?;
            let file_type = entry.file_type().map_err(|error| {
                PullMergeError::WorkdirReset(format!(
                    "failed to inspect {}: {error}",
                    entry.path().display()
                ))
            })?;
            let is_directory_reparse = fs::symlink_metadata(entry.path()).is_ok_and(|meta| {
                crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
            });
            if file_type.is_dir() && !file_type.is_symlink() && !is_directory_reparse {
                stack.push(entry.path());
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(workdir)
                .map(Path::to_path_buf)
                .unwrap_or_else(|_| entry.path());
            if !removed.contains(&relative) {
                return Ok(Some(relative));
            }
        }
    }
    Ok(None)
}

pub(crate) fn remove_empty_dir_tree(dir: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink()
        || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
    {
        return Err(std::io::Error::other(format!(
            "{} is a symbolic link",
            dir.display()
        )));
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let is_directory_reparse = fs::symlink_metadata(entry.path())
            .is_ok_and(|meta| crate::utils::worktree_blob::metadata_is_directory_reparse(&meta));
        if file_type.is_dir() && !file_type.is_symlink() && !is_directory_reparse {
            remove_empty_dir_tree(&entry.path())?;
        } else {
            return Err(std::io::Error::other(format!(
                "{} is not empty ({} is in the way)",
                dir.display(),
                entry.path().display()
            )));
        }
    }
    fs::remove_dir(dir)
}

pub(crate) fn prune_empty_parents(workdir: &Path, relative: &Path) {
    let mut current = relative.parent();
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() || fs::remove_dir(workdir.join(dir)).is_err() {
            break;
        }
        current = dir.parent();
    }
}

pub(crate) async fn reset_workdir_tracked_only(
    current_index: &Index,
    new_index: &Index,
) -> Result<(), PullMergeError> {
    let workdir = util::working_dir();
    let untracked_paths =
        worktree::untracked_workdir_paths(current_index).map_err(PullMergeError::IndexLoad)?;
    let ignore_case = path_case::effective_ignore_case_for_dir_sync(&workdir)
        .map_err(|error| PullMergeError::WorktreeCheck(error.to_string()))?;
    for untracked in &untracked_paths {
        for target_path in new_index.tracked_files() {
            if is_gitlink_index_path(new_index, &target_path).unwrap_or(false) {
                continue;
            }
            let same = worktree::paths_equal_with_ignore_case(untracked, &target_path, ignore_case);
            let nested = if ignore_case {
                !same && path_case::path_starts_with_casefold(untracked, &target_path)
            } else {
                untracked != &target_path && untracked.starts_with(&target_path)
            };
            if nested {
                return Err(PullMergeError::UntrackedDirectoryOverwrite {
                    dir: target_path.display().to_string(),
                });
            }
        }
    }
    if let Some(conflict) = worktree::untracked_overwrite_path_with_ignore_case(
        &untracked_paths,
        new_index,
        ignore_case,
    ) {
        return Err(PullMergeError::UntrackedOverwrite {
            path: conflict.display().to_string(),
        });
    }

    let new_tracked_paths: HashSet<_> = new_index.tracked_files().into_iter().collect();
    let writes: Vec<PathBuf> = new_tracked_paths
        .iter()
        .filter(|path| !is_gitlink_index_path(new_index, path).unwrap_or(false))
        .cloned()
        .collect();
    let mut guard_paths: Vec<String> = Vec::new();
    guard_paths.extend(
        new_index
            .tracked_entries(0)
            .into_iter()
            .map(|entry| entry.name.clone()),
    );
    for stage in 0u8..=3 {
        guard_paths.extend(
            current_index
                .tracked_entries(stage)
                .into_iter()
                .map(|entry| entry.name.clone()),
        );
    }
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &guard_paths)
        .await
        .map_err(|err| PullMergeError::WorktreeCheck(err.to_string()))?;
    let mut removals: Vec<PathBuf> = current_index
        .tracked_files()
        .into_iter()
        .filter(|path| !new_tracked_paths.contains(path))
        .filter(|path| !is_gitlink_index_path(current_index, path).unwrap_or(false))
        .collect();
    // Delete deepest entries first so nested directories empty cleanly before
    // a dir->file/symlink replacement runs (CSR2-14 / `#1008`).
    removals.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });
    refuse_symlink_traversal(&workdir, &writes, &removals)?;
    // Only paths whose index `(hash, mode)` actually changes are rewritten by
    // the apply loop below, so skip snapshotting byte-identical files.
    let changed_writes: Vec<&PathBuf> = writes
        .iter()
        .filter(|path| {
            let Ok(key) = normalized_path_to_index_key(path) else {
                return true;
            };
            let Some(entry) = new_index.get(key.as_ref(), 0) else {
                return true;
            };
            let Some(current) = current_index.get(key.as_ref(), 0) else {
                return true;
            };
            current.hash != entry.hash || current.mode != entry.mode
        })
        .collect();
    let rollback = crate::command::worktree_rollback::WorktreeRollback::capture(
        &workdir,
        changed_writes.iter().copied().chain(removals.iter()),
    )
    .map_err(|error| {
        PullMergeError::WorktreeCheck(format!("failed to snapshot worktree before merge: {error}"))
    })?;
    let apply_result: Result<(), PullMergeError> = async {
        for path_buf in &removals {
            let full_path = workdir.join(path_buf);
            // `exists()` FOLLOWS symlinks, so a dangling tracked link would
            // survive and then block the write of a path beneath it (MG-04: a
            // tracked symlink `foo` giving way to the directory `foo/`).
            if fs::symlink_metadata(&full_path).is_ok() {
                crate::utils::worktree_blob::remove_worktree_entry(&full_path).map_err(
                    |error| {
                        PullMergeError::WorkdirReset(format!("failed to remove entry: {error}"))
                    },
                )?;
                prune_empty_parents(&workdir, path_buf);
            }
        }

        for path_buf in new_index.tracked_files() {
            let path_key = index_path::normalize(path_to_index_key(&path_buf)?);
            if let Some(entry) = new_index.get(path_key.as_ref(), 0) {
                // Pass-through gitlink: nothing to materialize in the working tree.
                if entry.mode & 0o170000 == 0o160000 {
                    continue;
                }
                // A path whose result already matches HEAD need not be rewritten;
                // preserving its mtime also preserves unrelated working-tree edits.
                if let Some(current) = current_index.get(path_key.as_ref(), 0)
                    && current.hash == entry.hash
                    && current.mode == entry.mode
                {
                    continue;
                }
                let blob: Blob = load_object(&entry.hash).map_err(|error| {
                    PullMergeError::WorkdirReset(format!(
                        "failed to load blob {} for '{}': {error}",
                        entry.hash,
                        path_buf.display()
                    ))
                })?;
                write_workdir_entry(
                    &workdir,
                    &path_buf,
                    index_mode_to_tree_item_mode(entry.mode)?,
                    &blob.data,
                )
                .await
                .map_err(PullMergeError::WorkdirReset)?;
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = apply_result {
        return match rollback.rollback() {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(PullMergeError::WorkdirReset(format!(
                "{error}; rollback after failed merge write also failed: {rollback_error}"
            ))),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::prepare_workdir_file_target;

    #[cfg(unix)]
    fn make_dir_symlink(target: &Path, link: &Path) {
        std::os::unix::fs::symlink(target, link).expect("create symlink");
    }

    #[cfg(windows)]
    fn make_dir_symlink(target: &Path, link: &Path) {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link.as_os_str())
            .arg(target.as_os_str())
            .status()
            .expect("run mklink /J");
        assert!(status.success(), "create junction fixture");
    }

    #[test]
    fn symlink_ancestor_is_refused_before_create_dir_all() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let link = root.path().join("link");
        make_dir_symlink(outside.path(), &link);

        let error = prepare_workdir_file_target(root.path(), Path::new("link/child/file.txt"))
            .expect_err("symlink ancestor must be refused");
        assert!(error.contains("symbolic link"), "{error}");
        assert!(
            !outside.path().join("child").exists(),
            "create_dir_all ran through the symlink before the guard"
        );
    }
}
