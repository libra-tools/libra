//! Read-only stash selector completion provider (CP-11).
//!
//! Reads `<common_storage>/logs/refs/stash` directly as a bounded regular file without
//! acquiring `stash-stack.lock`, reconciling `refs/stash`, opening object blobs, or
//! running any storage mutation. Identical across both SQLite and Redb backends.

use std::{fs::File, io::Read};

use clap_complete::engine::CompletionCandidate;

use crate::internal::completion::context::{
    CompletionContext, MAX_CANDIDATES, candidate_with_help, current_prefix, finalize_candidates,
    maybe_apply_test_delay,
};

/// Upper bound on bytes read from `<common_storage>/logs/refs/stash` during completion.
const MAX_STASH_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// Entry point invoked by [`crate::internal::completion::registry`] for stash selectors
/// (`stash pop`, `stash apply`, `stash drop`, `stash show`, `stash branch`).
pub fn complete_stash(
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
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };

    let logs_root = repo.common_storage.join("logs");
    let stash_log = logs_root.join("refs").join("stash");
    let Ok(meta) = std::fs::symlink_metadata(&stash_log) else {
        return Vec::new();
    };
    // Strictly regular file, never follow symlinks or read unbounded files.
    if !meta.file_type().is_file() || meta.len() == 0 {
        return Vec::new();
    }

    let Ok(file) = File::open(&stash_log) else {
        return Vec::new();
    };
    let mut contents = String::new();
    if file
        .take(MAX_STASH_LOG_BYTES)
        .read_to_string(&mut contents)
        .is_err()
    {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut stash_index = 0usize;
    for raw_line in contents.lines() {
        if ctx.is_expired() {
            return Vec::new();
        }
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        // Validate the line starts with at least `<old_oid> <stash_oid>` tokens.
        let mut parts = line.split_whitespace();
        let (Some(_old_oid), Some(stash_oid)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !is_hex_oid(stash_oid) {
            continue;
        }

        let selector = format!("stash@{{{stash_index}}}");
        stash_index += 1;
        if !selector.starts_with(prefix) {
            continue;
        }
        let help = safe_stash_description(line);
        out.push(candidate_with_help(selector, Some(&help)));

        if out.len() >= MAX_CANDIDATES {
            break;
        }
    }

    // Preserve newest-first stack ordering (`stash@{0}`, `stash@{1}`, ...).
    finalize_candidates(out, prefix, true)
}

/// Derive a safe, non-sensitive description from a stash reflog line.
///
/// Deliberately omits custom user messages, commit subjects, and file contents so
/// sensitive payloads never appear in completion metadata (CP-11 AC3).
fn safe_stash_description(line: &str) -> String {
    if let Some((_, tail)) = line.split_once('\t') {
        let message = strip_generation_column(tail);
        for marker in ["WIP on ", "On "] {
            if let Some(rest) = message.strip_prefix(marker)
                && let Some((branch, _)) = rest.split_once(':')
            {
                let branch = branch.trim();
                if !branch.is_empty() && branch.len() <= 48 && !branch.chars().any(char::is_control)
                {
                    return format!("stash on {branch}");
                }
            }
        }
    }
    "stash entry".to_string()
}

fn strip_generation_column(tail: &str) -> &str {
    if let Some((head, gen_col)) = tail.rsplit_once('\t')
        && let Some(hex) = gen_col.strip_prefix("gen=")
        && hex.len() == 32
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return head;
    }
    tail
}

fn is_hex_oid(token: &str) -> bool {
    matches!(token.len(), 40 | 64) && token.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_stash_description_never_leaks_user_payloads() {
        let line = "0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 Dev <dev@example.com> 1700000000 +0000\tOn main: SECRET_API_KEY=sk-12345\tgen=0195a000000070008000000000000001";
        let desc = safe_stash_description(line);
        assert_eq!(desc, "stash on main");
        assert!(!desc.contains("SECRET_API_KEY"));
        assert!(!desc.contains("sk-12345"));

        let wip = "0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 Dev <dev@example.com> 1700000000 +0000\tWIP on feat/auth: deadbee private commit subject";
        let wip_desc = safe_stash_description(wip);
        assert_eq!(wip_desc, "stash on feat/auth");
        assert!(!wip_desc.contains("private commit subject"));
    }
}
