//! Read-only registered worktree selector completion provider (CP-10).
//!
//! Reads `<common_storage>/worktrees.json` (and `<common_storage>/worktrees-fuse.json`
//! on Unix) strictly read-only without acquiring locks, migrating registry layouts, or
//! mutating worktree state. Creation/destination paths (`worktree add`, `worktree move --path`)
//! retain their static creation/directory semantics.

use std::collections::BTreeMap;

use clap_complete::engine::CompletionCandidate;
use libra_core::internal::worktree_registry::{self, WorktreeEntry, WorktreeEntryState};

use crate::internal::completion::context::{
    CompletionContext, MAX_CANDIDATES, candidate_with_help, current_prefix, finalize_candidates,
    maybe_apply_test_delay,
};

/// Upper bound on bytes read from `<common_storage>/worktrees*.json` during completion.
const MAX_WORKTREE_REGISTRY_BYTES: usize = 4 * 1024 * 1024;

/// Filter over registered worktrees matching the consuming subcommand's rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeFilter {
    /// Active non-main linked worktrees (`remove`, `move`, `doctor --adopt-info-to`).
    LinkedActive,
    /// Active unlocked non-main linked worktrees (`lock`).
    LinkedUnlocked,
    /// Active locked non-main linked worktrees (`unlock`).
    LinkedLocked,
    /// All active registered worktrees including main (`repair`).
    AllActive,
}

/// Worktree selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeCompletionMode {
    /// Registered worktree logical names (`entry.name`).
    ExistingName(WorktreeFilter),
    /// Registered worktree filesystem paths (`entry.path`).
    ExistingPath(WorktreeFilter),
    /// Registered FUSE worktree mountpoint paths (`worktree umount` on Unix).
    #[cfg(unix)]
    FuseMountPath,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for worktree selectors.
pub fn complete_worktrees(
    ctx: &CompletionContext,
    mode: WorktreeCompletionMode,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };

    let mut top: BTreeMap<String, &'static str> = BTreeMap::new();
    let insert_bounded =
        |map: &mut BTreeMap<String, &'static str>, value: String, help: &'static str| {
            if !value.starts_with(prefix) {
                return;
            }
            map.entry(value).or_insert(help);
            if map.len() > MAX_CANDIDATES {
                let _ = map.pop_last();
            }
        };

    match mode {
        WorktreeCompletionMode::ExistingName(filter) => {
            let Ok(Some(state)) = worktree_registry::load_state_readonly_bounded_at(
                &repo.common_storage,
                MAX_WORKTREE_REGISTRY_BYTES,
            ) else {
                return Vec::new();
            };
            for entry in &state.entries {
                if ctx.is_expired() {
                    return Vec::new();
                }
                if !entry_matches_filter(entry, filter) {
                    continue;
                }
                if let Some(name) = entry.name.as_deref()
                    && !name.is_empty()
                {
                    insert_bounded(&mut top, name.to_string(), worktree_entry_help(entry));
                }
            }
        }
        WorktreeCompletionMode::ExistingPath(filter) => {
            let Ok(maybe_state) = worktree_registry::load_state_readonly_bounded_at(
                &repo.common_storage,
                MAX_WORKTREE_REGISTRY_BYTES,
            ) else {
                return Vec::new();
            };
            match maybe_state {
                Some(state) => {
                    for entry in &state.entries {
                        if ctx.is_expired() {
                            return Vec::new();
                        }
                        if !entry_matches_filter(entry, filter) || entry.path.is_empty() {
                            continue;
                        }
                        insert_bounded(&mut top, entry.path.clone(), worktree_entry_help(entry));
                    }
                }
                None if filter == WorktreeFilter::AllActive => {
                    if repo.common_storage.file_name()
                        == Some(std::ffi::OsStr::new(libra_core::utils::util::ROOT_DIR))
                        && let Some(parent) = repo.common_storage.parent()
                    {
                        let main_path =
                            std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                        if let Some(s) = main_path.to_str()
                            && !s.is_empty()
                        {
                            insert_bounded(&mut top, s.to_string(), "main worktree");
                        }
                    }
                }
                None => return Vec::new(),
            }
        }
        #[cfg(unix)]
        WorktreeCompletionMode::FuseMountPath => {
            let Ok(paths) = worktree_registry::registered_fuse_worktree_paths_bounded(
                &repo.common_storage,
                MAX_WORKTREE_REGISTRY_BYTES,
            ) else {
                return Vec::new();
            };
            for p in paths {
                if ctx.is_expired() {
                    return Vec::new();
                }
                if let Some(s) = p.to_str()
                    && !s.is_empty()
                {
                    insert_bounded(&mut top, s.to_string(), "FUSE worktree");
                }
            }
        }
    }

    let out: Vec<CompletionCandidate> = top
        .into_iter()
        .map(|(value, help)| candidate_with_help(value, Some(help)))
        .collect();
    finalize_candidates(out, prefix, true)
}

fn entry_matches_filter(entry: &WorktreeEntry, filter: WorktreeFilter) -> bool {
    if entry.state != WorktreeEntryState::Active {
        return false;
    }
    match filter {
        WorktreeFilter::LinkedActive => !entry.is_main,
        WorktreeFilter::LinkedUnlocked => !entry.is_main && !entry.locked,
        WorktreeFilter::LinkedLocked => !entry.is_main && entry.locked,
        WorktreeFilter::AllActive => true,
    }
}

fn worktree_entry_help(entry: &WorktreeEntry) -> &'static str {
    if entry.is_main {
        "main worktree"
    } else if entry.locked {
        "locked worktree"
    } else {
        "linked worktree"
    }
}
