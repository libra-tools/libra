//! Local push target for `push` to a local Git repository (issues/480 HP-08).
//!
//! The target is opened BY PATH (no cwd switch). Objects are encoded into a Git
//! pack and written to the target's objects directory alongside an `.idx`; refs
//! are updated atomically via `<ref>.lock` + rename (loose) or a `packed-refs`
//! rewrite when the ref lives there. A rejected update leaves the target
//! untouched.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::pack::entry::Entry,
};

use crate::{command::index_pack_v2, internal::pack_writer};

/// Apply a local push update to a Git target repository at `target_path`.
pub(crate) async fn apply_local_push_to_git(
    target_path: &Path,
    hash_kind: HashKind,
    updates: &[crate::command::push::PushRefUpdate],
    objs: &HashSet<Entry>,
    _dry_run: bool,
    _force_override: bool,
) -> Result<(), String> {
    let git_dir = git_dir_for(target_path);
    let objects_dir = git_dir.join("objects");
    write_pack(&objects_dir, objs).await?;
    apply_refs(target_path, &git_dir, updates, hash_kind)?;
    Ok(())
}

/// Determine the Git directory for a target path (the `.git` subdir for a
/// non-bare checkout, or the path itself for a bare repository).
fn git_dir_for(target: &Path) -> PathBuf {
    let dot_git = target.join(".git");
    if dot_git.is_dir() {
        dot_git
    } else {
        target.to_path_buf()
    }
}

/// Encode the pushed objects into a self-contained pack and write the pack +
/// idx into the Git target's objects directory. The pack name derives from the
/// object ids so it is idempotent.
async fn write_pack(objects_dir: &Path, objs: &HashSet<Entry>) -> Result<(), String> {
    if objs.is_empty() {
        return Ok(());
    }
    let pack_dir = objects_dir.join("pack");
    std::fs::create_dir_all(&pack_dir).map_err(|e| {
        format!(
            "failed to create Git pack dir '{}': {e}",
            pack_dir.display()
        )
    })?;

    let mut entries = objs.iter().cloned().collect::<Vec<_>>();
    entries.sort_by_key(|a| a.hash);
    let hash_kind = git_internal::hash::get_hash_kind();
    let pack_data = pack_writer::encode_pack_bytes(entries, hash_kind)
        .await
        .map_err(|e| format!("failed to encode Git pack: {e}"))?;

    let pack_oid = ObjectHash::new_for_kind(hash_kind, &pack_data).to_string();
    let pack_name = format!("pack-{pack_oid}");
    let pack_path = pack_dir.join(format!("{pack_name}.pack"));
    let idx_path = pack_dir.join(format!("{pack_name}.idx"));

    if !pack_path.exists() {
        std::fs::write(&pack_path, &pack_data)
            .map_err(|e| format!("failed to write Git pack '{}': {e}", pack_path.display()))?;
        index_pack_v2::build_index_v2(
            pack_path.to_str().ok_or("non-utf8 pack path")?,
            idx_path.to_str().ok_or("non-utf8 idx path")?,
        )
        .map_err(|e| format!("failed to build Git idx '{}': {e}", idx_path.display()))?;
    }
    Ok(())
}

#[cfg(debug_assertions)]
fn should_fail_git_ref_after_first() -> bool {
    std::env::var_os("LIBRA_TEST").as_deref() == Some(std::ffi::OsStr::new("1"))
        && std::env::var_os("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST").as_deref()
            == Some(std::ffi::OsStr::new("1"))
}

#[cfg(not(debug_assertions))]
fn should_fail_git_ref_after_first() -> bool {
    false
}

/// Apply ref updates to the Git target. Loose refs are written via a
/// `<ref>.lock` atomic rename; refs living in `packed-refs` are rewritten
/// under a `packed-refs.lock`. Deletions remove the loose ref and/or the
/// packed-refs line.
fn apply_refs(
    target_path: &Path,
    git_dir: &Path,
    updates: &[crate::command::push::PushRefUpdate],
    hash_kind: HashKind,
) -> Result<(), String> {
    for (idx, update) in updates.iter().enumerate() {
        let ref_name = update.remote_ref.trim_start_matches("refs/");
        let ref_path = git_dir.join("refs").join(ref_name);
        match update.kind {
            crate::command::push::PushRefUpdateKind::Update => {
                let oid = update.new_oid.as_str();
                if ObjectHash::from_hex_for_kind(hash_kind, oid).is_err() {
                    return Err(format!("invalid object id '{oid}' for '{ref_name}'"));
                }
                if (target_path.join(".git").is_dir()
                    || git_dir.file_name().is_some_and(|name| name == ".git"))
                    && crate::internal::protocol::local_push_git::current_branch(git_dir).as_deref()
                        == Some(update.remote_ref.as_str())
                {
                    return Err(format!(
                        "refusing to update checked-out branch '{}' in a non-bare Git target",
                        update.remote_ref
                    ));
                }
                if let Some(parent) = ref_path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!("failed to create ref dir '{}': {e}", parent.display())
                    })?;
                }
                let lock = git_dir.join("refs").join(format!("{ref_name}.lock"));
                let mut lock_file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock)
                    .map_err(|e| format!("failed to create ref lock '{}': {e}", lock.display()))?;
                use std::io::Write;
                lock_file
                    .write_all(format!("{oid}\n").as_bytes())
                    .map_err(|e| format!("failed to write ref lock '{}': {e}", lock.display()))?;
                std::fs::rename(&lock, &ref_path)
                    .map_err(|e| format!("failed to commit Git ref '{ref_name}': {e}"))?;
                write_reflog(target_path, git_dir, update)?;
            }
            crate::command::push::PushRefUpdateKind::Delete => {
                if ref_path.exists() {
                    std::fs::remove_file(&ref_path)
                        .map_err(|e| format!("failed to delete Git ref '{ref_name}': {e}"))?;
                }
                rewrite_packed_refs(git_dir, &update.remote_ref)?;
                write_reflog(target_path, git_dir, update)?;
            }
        }
        if idx == 0 && should_fail_git_ref_after_first() {
            return Err("LIBRA_TEST_PUSH_FAIL_GIT_REF_AFTER_FIRST failpoint".to_string());
        }
    }
    Ok(())
}

/// Remove one ref from `packed-refs` under `packed-refs.lock`. A loose ref
/// deletion must also clear the packed entry or `git show-ref` still sees it.
fn rewrite_packed_refs(git_dir: &Path, full_ref: &str) -> Result<(), String> {
    let packed = git_dir.join("packed-refs");
    let Ok(contents) = std::fs::read_to_string(&packed) else {
        return Ok(());
    };
    let mut kept = String::new();
    let mut removed = false;
    let mut skip_peeled = false;
    for line in contents.lines() {
        if skip_peeled {
            if line.starts_with('^') {
                skip_peeled = false;
                continue;
            }
            skip_peeled = false;
        }
        let packed_ref_name = line.split_whitespace().nth(1);
        if packed_ref_name == Some(full_ref) {
            removed = true;
            skip_peeled = true;
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    if !removed {
        return Ok(());
    }
    let lock = git_dir.join("packed-refs.lock");
    std::fs::write(&lock, kept)
        .map_err(|e| format!("failed to write packed-refs lock '{}': {e}", lock.display()))?;
    std::fs::rename(&lock, &packed)
        .map_err(|e| format!("failed to rewrite packed-refs '{}': {e}", packed.display()))
}

/// Append a Git reflog entry when the target's `core.logAllRefUpdates` allows
/// it. Branch logs default to enabled; an explicit `false` disables them.
fn write_reflog(
    target_path: &Path,
    git_dir: &Path,
    update: &crate::command::push::PushRefUpdate,
) -> Result<(), String> {
    if !update.remote_ref.starts_with("refs/heads/") || !reflog_enabled(target_path, git_dir) {
        return Ok(());
    }
    let log_path = git_dir.join("logs").join(&update.remote_ref);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create reflog dir '{}': {e}", parent.display()))?;
    }
    let old = update
        .old_oid
        .clone()
        .unwrap_or_else(|| "0".repeat(update.new_oid.len()));
    let new = match update.kind {
        crate::command::push::PushRefUpdateKind::Delete => "0".repeat(update.new_oid.len()),
        crate::command::push::PushRefUpdateKind::Update => update.new_oid.clone(),
    };
    let committer = reflog_identity(target_path, git_dir);
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let line = format!("{old} {new} {committer} {timestamp} +0000\tpush\n");
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("failed to open reflog '{}': {e}", log_path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("failed to append reflog '{}': {e}", log_path.display()))
}

fn reflog_enabled(target_path: &Path, git_dir: &Path) -> bool {
    let config = target_config_path(target_path, git_dir);
    let Ok(contents) = std::fs::read_to_string(config) else {
        return true;
    };
    let mut in_core = false;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_core = line.eq_ignore_ascii_case("[core]");
            continue;
        }
        if in_core
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("logallrefupdates")
        {
            return !value.trim().eq_ignore_ascii_case("false");
        }
    }
    true
}

fn reflog_identity(target_path: &Path, git_dir: &Path) -> String {
    let config = target_config_path(target_path, git_dir);
    let Ok(contents) = std::fs::read_to_string(config) else {
        return "Libra <libra@localhost>".to_string();
    };
    let mut section = String::new();
    let mut name = None;
    let mut email = None;
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line.trim_matches(['[', ']']).to_ascii_lowercase();
            continue;
        }
        if section == "user"
            && let Some((key, value)) = line.split_once('=')
        {
            match key.trim().to_ascii_lowercase().as_str() {
                "name" => name = Some(value.trim().to_string()),
                "email" => email = Some(value.trim().to_string()),
                _ => {}
            }
        }
    }
    format!(
        "{} <{}>",
        name.unwrap_or_else(|| "Libra".to_string()),
        email.unwrap_or_else(|| "libra@localhost".to_string())
    )
}

fn target_config_path(_target_path: &Path, git_dir: &Path) -> PathBuf {
    git_dir.join("config")
}

fn current_branch(git_dir: &Path) -> Option<String> {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    head.strip_prefix("ref: ")
        .map(|value| value.trim().to_string())
}
