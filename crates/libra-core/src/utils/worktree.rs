//! Worktree helpers shared across commands.

use std::path::{Path, PathBuf};

use git_internal::internal::index::Index;

use crate::utils::{
    ignore::{self, IgnorePolicy},
    index_path, path_case, util,
};

/// Returns a list of paths in the working directory that are not tracked in the index.
///
/// This function lists all files in the working directory, filters them based on ignore rules
/// (like .gitignore), and checks if they are present in the index.
///
/// # Arguments
///
/// * `current_index` - The git index to check against
///
/// # Returns
///
/// A vector of paths that exist in the working directory but are not tracked in the index.
///
/// # Errors
///
/// Returns an error if:
/// * Failed to list working directory files
/// * A path contains invalid UTF-8
pub fn untracked_workdir_paths(current_index: &Index) -> Result<Vec<PathBuf>, String> {
    let workdir_files = util::list_workdir_files().map_err(|e| e.to_string())?;
    let visible_files =
        ignore::filter_workdir_paths(workdir_files, IgnorePolicy::Respect, current_index);
    let mut untracked = Vec::new();
    for path in visible_files {
        let key = index_path::key_from_path(&path)
            .ok_or_else(|| format!("path {:?} is not valid UTF-8", path))?;
        if !index_has_any_stage(current_index, &key) {
            untracked.push(path);
        }
    }
    Ok(untracked)
}

/// Checks if a path is present in the index at any stage (0-3).
///
/// The index stores canonical `/`-separated keys on every platform, so
/// native worktree spellings are normalized before the lookup.
pub fn index_has_any_stage(index: &Index, path: &str) -> bool {
    let key = index_path::normalize(path);
    (0..=3).any(|stage| index.tracked(key.as_ref(), stage))
}

/// Checks if any untracked files would be overwritten by files in the new index.
///
/// Returns the first untracked path that conflicts with a tracked path in the new index.
///
/// # Arguments
///
/// * `untracked` - List of untracked file paths in the working directory
/// * `new_index` - The new index to check against
///
/// # Returns
///
/// The first untracked path that would be overwritten, or `None` if no conflicts exist.
///
/// # Example
///
/// ```ignore
/// let untracked = untracked_workdir_paths(&current_index)?;
/// if let Some(conflicting_path) = untracked_overwrite_path(&untracked, &new_index) {
///     return Err(format!("Untracked file would be overwritten: {:?}", conflicting_path));
/// }
/// ```
pub fn untracked_overwrite_path(untracked: &[PathBuf], new_index: &Index) -> Option<PathBuf> {
    untracked_overwrite_path_with_ignore_case(
        untracked,
        new_index,
        path_case::probe_workdir_ignore_case(),
    )
}

/// Case-policy-aware variant of [`untracked_overwrite_path`].
///
/// Command layers resolve `core.ignorecase` asynchronously and pass the result
/// here so an explicit configuration override is honored on every filesystem.
pub fn untracked_overwrite_path_with_ignore_case(
    untracked: &[PathBuf],
    new_index: &Index,
    ignore_case: bool,
) -> Option<PathBuf> {
    // A `160000` gitlink materializes at most as an empty DIRECTORY placeholder
    // and Libra writes no submodule content inside it (ADR-MG-01), so untracked
    // files *under* that path belong to the submodule's own checkout and are
    // not something the operation would overwrite. The gitlink path ITSELF is
    // still checked: a plain file or symlink sitting there WOULD be removed to
    // make room for the directory (`restore::restore_target_to_file_typed`).
    let new_tracked: Vec<(PathBuf, bool)> = new_index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| {
            (
                PathBuf::from(&entry.name),
                entry.mode & 0o170000 == 0o160000,
            )
        })
        .collect();
    for untracked_path in untracked {
        for (tracked_path, is_gitlink) in &new_tracked {
            let overwritten = if *is_gitlink {
                paths_equal_with_ignore_case(untracked_path, tracked_path, ignore_case)
            } else {
                paths_conflict_with_ignore_case(untracked_path, tracked_path, ignore_case)
            };
            if overwritten {
                return Some(untracked_path.clone());
            }
        }
    }
    None
}

/// Determines if two paths conflict with each other.
///
/// A conflict occurs if:
/// - The paths are identical, or
/// - One path is an ancestor directory of the other (e.g., "foo" conflicts with "foo/bar")
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use libra_core::utils::worktree::paths_conflict;
///
/// assert!(paths_conflict(Path::new("foo"), Path::new("foo"))); // Identical
/// assert!(paths_conflict(Path::new("foo"), Path::new("foo/bar"))); // Parent/child
/// assert!(paths_conflict(Path::new("foo/bar"), Path::new("foo"))); // Child/parent
/// assert!(!paths_conflict(Path::new("foo"), Path::new("bar"))); // Unrelated
/// ```
pub fn paths_conflict(left: &Path, right: &Path) -> bool {
    paths_conflict_with_ignore_case(left, right, path_case::probe_workdir_ignore_case())
}

/// Whether `left` and `right` name the same path under the selected case
/// sensitivity policy.
pub fn paths_equal_with_ignore_case(left: &Path, right: &Path, ignore_case: bool) -> bool {
    left == right
        || (ignore_case
            && path_case::path_starts_with_casefold(left, right)
            && path_case::path_starts_with_casefold(right, left))
}

/// Component-wise path conflict check with an explicit case-sensitivity policy.
///
/// When `ignore_case` is true, paths are folded per component: `Readme.md`
/// conflicts with `readme.md`, and `Docs\notes.txt` conflicts with the file
/// `docs`. Sibling names that merely share a case-folded prefix (`FooBar` vs
/// `Foo`) do not conflict.
pub fn paths_conflict_with_ignore_case(left: &Path, right: &Path, ignore_case: bool) -> bool {
    if left == right || left.starts_with(right) || right.starts_with(left) {
        return true;
    }
    ignore_case
        && (path_case::path_starts_with_casefold(left, right)
            || path_case::path_starts_with_casefold(right, left))
}

#[cfg(test)]
mod tests {
    use git_internal::{hash::ObjectHash, internal::index::IndexEntry};

    use super::*;

    fn entry(name: &str, mode: u32) -> IndexEntry {
        let mut entry = IndexEntry::new_from_blob(
            name.to_string(),
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            0,
        );
        entry.mode = mode;
        entry
    }

    #[test]
    fn index_has_any_stage_normalizes_worktree_keys() {
        let mut index = Index::new();
        index.add(entry("src/main.rs", 0o100644));

        assert!(index_has_any_stage(&index, "src/main.rs"));
        #[cfg(windows)]
        assert!(index_has_any_stage(&index, r"src\main.rs"));
        assert!(!index_has_any_stage(&index, "src/other.rs"));
    }

    #[test]
    fn paths_conflict_honors_case_insensitive_view() {
        let nested = if cfg!(windows) {
            Path::new(r"Docs\notes.txt")
        } else {
            Path::new("Docs/notes.txt")
        };

        assert!(!paths_conflict_with_ignore_case(
            Path::new("Readme.md"),
            Path::new("readme.md"),
            false
        ));
        assert!(paths_conflict_with_ignore_case(
            Path::new("Readme.md"),
            Path::new("readme.md"),
            true
        ));
        assert!(paths_conflict_with_ignore_case(
            nested,
            Path::new("docs"),
            true
        ));
        assert!(!paths_conflict_with_ignore_case(
            nested,
            Path::new("doc"),
            true
        ));
    }

    #[test]
    fn untracked_overwrite_path_uses_casefold_when_enabled() {
        let mut index = Index::new();
        index.add(entry("readme.md", 0o100644));
        index.add(entry("docs", 0o100644));
        index.add(entry("submodule", 0o160000));

        let readme = vec![PathBuf::from("Readme.md")];
        assert_eq!(
            untracked_overwrite_path_with_ignore_case(&readme, &index, true),
            Some(PathBuf::from("Readme.md"))
        );
        assert_eq!(
            untracked_overwrite_path_with_ignore_case(&readme, &index, false),
            None
        );

        let nested = vec![if cfg!(windows) {
            PathBuf::from(r"Docs\notes.txt")
        } else {
            PathBuf::from("Docs/notes.txt")
        }];
        assert_eq!(
            untracked_overwrite_path_with_ignore_case(&nested, &index, true),
            nested.first().cloned()
        );

        let inside_gitlink = vec![PathBuf::from("submodule/inside.txt")];
        assert_eq!(
            untracked_overwrite_path_with_ignore_case(&inside_gitlink, &index, true),
            None
        );
        let exact_gitlink = vec![PathBuf::from("Submodule")];
        assert_eq!(
            untracked_overwrite_path_with_ignore_case(&exact_gitlink, &index, true),
            Some(PathBuf::from("Submodule"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn paths_conflict_probes_windows_workdir_case() {
        let repo = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(repo.path().join(".libra")).expect("create .libra");
        std::fs::write(repo.path().join(".libra").join("libra.db"), b"")
            .expect("write minimal repo database marker");
        let _pin = crate::internal::worktree_scope::WorktreeScope::pin_request_scope(
            repo.path().to_path_buf(),
        );

        assert!(paths_conflict(
            Path::new("Readme.md"),
            Path::new("readme.md")
        ));
        assert!(paths_conflict(
            Path::new(r"Docs\notes.txt"),
            Path::new("docs")
        ));
    }
}
