//! Read-only automation rule name completion provider (CP-16).
//!
//! Reads scoped `automations.toml` matching `AutomationConfig::load_from_working_dir`
//! whole-file overlay-wins resolution (linked worktree `<gitdir>/automations.toml`
//! overrides `<common_storage>/automations.toml` completely) without executing or
//! scheduling any rule action. Malformed configuration fails closed to empty candidates.

use std::{fs::File, io::Read, path::Path};

use clap_complete::engine::CompletionCandidate;
use libra_core::internal::worktree_registry;

use crate::internal::{
    ai::automation::AutomationConfig,
    completion::context::{
        CompletionContext, candidate_with_help, current_prefix, finalize_candidates,
        maybe_apply_test_delay,
    },
};

/// Upper bound on bytes read from `automations.toml` during completion.
const MAX_AUTOMATIONS_TOML_BYTES: u64 = 1024 * 1024;

/// Entry point invoked by [`crate::internal::completion::registry`] for
/// `automation run --rule`.
pub fn complete_automation_rules(
    ctx: &CompletionContext,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };

    let Some(contents) = load_scoped_automations_toml_readonly(ctx) else {
        return Vec::new();
    };
    if contents.trim().is_empty() {
        return Vec::new();
    }
    let Ok(config) = AutomationConfig::from_toml_str(&contents) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for rule in config.rules {
        let id = rule.id.trim();
        if id.is_empty() {
            continue;
        }
        // Safe structured help only: never expose action.prompt, action.command, or action.url.
        let status = if rule.enabled { "" } else { " (disabled)" };
        let help = format!("{} -> {}{status}", rule.trigger.kind(), rule.action.kind());
        out.push(candidate_with_help(id.to_string(), Some(&help)));
    }

    finalize_candidates(out, prefix, false)
}

fn load_scoped_automations_toml_readonly(ctx: &CompletionContext) -> Option<String> {
    if let Some(repo) = ctx.discover_repo() {
        // Match `require_registered_worktree_scope`: unregistered linked worktrees fail closed.
        if repo.is_linked_worktree()
            && let Some(wt_id) = repo.worktree_id.as_deref()
            && worktree_registry::registry_knows_linked_worktree_in_storage(
                &repo.common_storage,
                wt_id,
                Some(repo.workdir.as_path()),
            ) == Some(false)
        {
            return None;
        }

        // Whole-file overlay-wins for linked worktrees (`<gitdir>/automations.toml`).
        if repo.is_linked_worktree() {
            let overlay = repo.worktree_gitdir.join("automations.toml");
            match std::fs::symlink_metadata(&overlay) {
                Ok(meta) => {
                    if !meta.file_type().is_file() {
                        // Fail closed on non-regular overlay file (symlink/directory).
                        return None;
                    }
                    return read_bounded_utf8(&overlay);
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }

        let common = repo.common_storage.join("automations.toml");
        return read_regular_file_if_present(&common);
    }

    // Outside a repository: mirror `AutomationConfig::load_from_working_dir` fallback.
    let cwd = ctx.effective_cwd()?;
    let path = cwd.join(".libra").join("automations.toml");
    read_regular_file_if_present(&path)
}

fn read_regular_file_if_present(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    read_bounded_utf8(path)
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut contents = String::new();
    file.take(MAX_AUTOMATIONS_TOML_BYTES)
        .read_to_string(&mut contents)
        .ok()?;
    Some(contents)
}
