//! Safe repair for legacy Windows index path separators.
//!
//! Git records repository-relative paths with `/` on every platform. Older
//! Libra releases on Windows wrote `\` into the index, so the repository can
//! contain valid committed paths that no longer match the index representation
//! used by cross-platform tools. Repair is deliberately explicit: it changes
//! only entry names, writes the index atomically, and refuses when a target
//! worktree file is missing or a canonical key already exists.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path},
};

use git_internal::internal::index::Index;
use serde::Serialize;

use super::{WorktreeError, WorktreeResult};
use crate::{
    internal::head::Head,
    utils::{atomic_write, path, util},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IndexPathRepairOutput {
    pub(crate) changed: bool,
    pub(crate) dry_run: bool,
    pub(crate) rewritten_entries: usize,
    pub(crate) rewritten_paths: usize,
    pub(crate) notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlannedRewrite {
    old: String,
    new: String,
    stage: u8,
}

fn canonical_index_path(name: &str) -> Option<String> {
    if !name.contains('\\') {
        return None;
    }
    Some(name.replace('\\', "/"))
}

fn validate_canonical_path(name: &str) -> WorktreeResult<()> {
    let path = Path::new(name);
    if name.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(WorktreeError::OperationBlocked(format!(
            "legacy index path '{name}' cannot be represented safely as a canonical Git path"
        )));
    }
    Ok(())
}

fn plan_rewrites(index: &Index, workdir: &Path) -> WorktreeResult<Vec<PlannedRewrite>> {
    let mut rewrites = Vec::new();
    let mut seen = HashSet::new();
    for stage in 0..=3 {
        for entry in index.tracked_entries(stage) {
            let Some(new) = canonical_index_path(&entry.name) else {
                continue;
            };
            validate_canonical_path(&new)?;
            if index.tracked(&new, entry.flags.stage) {
                return Err(WorktreeError::OperationBlocked(format!(
                    "cannot repair index path '{}': canonical path '{new}' already exists at stage {}; resolve the duplicate manually",
                    entry.name, entry.flags.stage
                )));
            }
            if !seen.insert((new.clone(), entry.flags.stage)) {
                return Err(WorktreeError::OperationBlocked(format!(
                    "cannot repair index: multiple legacy entries map to '{new}' at stage {}",
                    entry.flags.stage
                )));
            }
            if entry.flags.stage == 0 && !entry.flags.skip_worktree {
                let native = workdir.join(&new);
                match fs::symlink_metadata(&native) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(WorktreeError::OperationBlocked(format!(
                            "cannot repair index path '{}': worktree path '{}' is missing; restore or stage the deletion before retrying",
                            entry.name,
                            native.display()
                        )));
                    }
                    Err(error) => {
                        return Err(WorktreeError::IoRead(format!(
                            "cannot inspect worktree path '{}': {error}",
                            native.display()
                        )));
                    }
                }
            }
            rewrites.push(PlannedRewrite {
                old: entry.name.clone(),
                new,
                stage: entry.flags.stage,
            });
        }
    }
    rewrites.sort_by(|left, right| {
        left.new
            .cmp(&right.new)
            .then_with(|| left.stage.cmp(&right.stage))
    });
    Ok(rewrites)
}

fn apply_rewrites(mut index: Index, rewrites: &[PlannedRewrite]) -> WorktreeResult<Index> {
    let replacements: HashMap<(&str, u8), &str> = rewrites
        .iter()
        .map(|rewrite| ((rewrite.old.as_str(), rewrite.stage), rewrite.new.as_str()))
        .collect();

    let keys: Vec<(String, u8)> = (0..=3)
        .flat_map(|stage| {
            index
                .tracked_entries(stage)
                .into_iter()
                .map(|entry| (entry.name.clone(), entry.flags.stage))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut repaired = Index::new();
    for (name, stage) in keys {
        let mut entry = index.remove(&name, stage).ok_or_else(|| {
            WorktreeError::OperationBlocked(format!(
                "index entry '{name}' disappeared while applying the repair plan"
            ))
        })?;
        if let Some(new) = replacements.get(&(entry.name.as_str(), entry.flags.stage)) {
            entry.name = (*new).to_string();
            entry.flags.name_length = u16::try_from(entry.name.len()).map_err(|_| {
                WorktreeError::OperationBlocked(format!(
                    "canonical index path '{}' exceeds the 16-bit index name limit",
                    entry.name
                ))
            })?;
        }
        repaired.add(entry);
    }
    Ok(repaired)
}

/// Rewrite legacy backslash index keys to canonical `/` keys.
///
/// The operation is available only on Windows because a backslash is a legal
/// literal filename byte on Unix. The dry-run computes and validates the same
/// plan without writing.
pub(crate) async fn repair_index_paths(dry_run: bool) -> WorktreeResult<IndexPathRepairOutput> {
    if !cfg!(windows) {
        return Err(WorktreeError::OperationBlocked(
            "index path repair applies only on Windows; backslash is a valid filename on Unix"
                .into(),
        ));
    }
    if Head::current_commit().await.is_none() {
        return Err(WorktreeError::OperationBlocked(
            "cannot repair index paths before the repository has a commit".into(),
        ));
    }

    let index_path = path::index();
    let index = Index::load(&index_path).map_err(|error| {
        WorktreeError::IoRead(format!(
            "cannot load index '{}' for path repair: {error}",
            index_path.display()
        ))
    })?;
    let workdir = util::working_dir();
    let rewrites = plan_rewrites(&index, &workdir)?;
    if rewrites.is_empty() {
        return Ok(IndexPathRepairOutput {
            changed: false,
            dry_run,
            rewritten_entries: 0,
            rewritten_paths: 0,
            notes: vec!["index paths are already canonical".into()],
        });
    }

    let repaired = apply_rewrites(index, &rewrites)?;
    if !dry_run {
        let parent = index_path.parent().ok_or_else(|| {
            WorktreeError::IoWrite(format!(
                "cannot repair index '{}': path has no parent directory",
                index_path.display()
            ))
        })?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temporary = parent.join(format!(
            ".libra-index-repair-{}-{nonce}.tmp",
            std::process::id()
        ));
        if let Err(error) = repaired.save(&temporary) {
            let _ = fs::remove_file(&temporary);
            return Err(WorktreeError::IoWrite(format!(
                "cannot serialize repaired index '{}': {error}",
                index_path.display()
            )));
        }
        let bytes = match fs::read(&temporary) {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(WorktreeError::IoWrite(format!(
                    "cannot read repaired index staging file '{}': {error}",
                    temporary.display()
                )));
            }
        };
        let _ = fs::remove_file(&temporary);
        atomic_write::write_atomic(&index_path, &bytes, true).map_err(|error| {
            WorktreeError::IoWrite(format!(
                "cannot replace index '{}' with the repaired version: {error}",
                index_path.display()
            ))
        })?;
    }

    let rewritten_paths = rewrites
        .iter()
        .map(|rewrite| rewrite.new.as_str())
        .collect::<HashSet<_>>()
        .len();
    let status_note = if dry_run {
        "dry run: no index bytes were changed"
    } else {
        "index replaced atomically; worktree files and objects were not modified"
    };
    Ok(IndexPathRepairOutput {
        changed: true,
        dry_run,
        rewritten_entries: rewrites.len(),
        rewritten_paths,
        notes: vec![
            format!(
                "rewrote {} index entr{} across {} path{}",
                rewrites.len(),
                if rewrites.len() == 1 { "y" } else { "ies" },
                rewritten_paths,
                if rewritten_paths == 1 { "" } else { "s" }
            ),
            status_note.into(),
        ],
    })
}

pub(crate) fn render_index_path_repair(
    result: &IndexPathRepairOutput,
    output: &crate::utils::output::OutputConfig,
) -> crate::utils::error::CliResult<()> {
    if output.is_json() {
        return crate::utils::output::emit_json_data("worktree.repair.index-paths", result, output);
    }
    if output.quiet {
        return Ok(());
    }
    if !result.changed {
        println!("Index paths are already canonical.");
        return Ok(());
    }
    println!(
        "{} {} legacy index entr{} across {} path{}.",
        if result.dry_run {
            "Would rewrite"
        } else {
            "Rewrote"
        },
        result.rewritten_entries,
        if result.rewritten_entries == 1 {
            "y"
        } else {
            "ies"
        },
        result.rewritten_paths,
        if result.rewritten_paths == 1 { "" } else { "s" }
    );
    for note in &result.notes {
        println!("  {note}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use git_internal::{
        hash::{HashKind, ObjectHash, set_hash_kind_for_test},
        internal::index::{Index, IndexEntry},
    };

    use super::*;

    fn entry(name: &str, stage: u8) -> IndexEntry {
        let hash = ObjectHash::from_bytes_for_kind(HashKind::Sha1, &[1; 20]).expect("hash");
        let mut entry = IndexEntry::new_from_blob(name.to_string(), hash, 0);
        entry.flags.stage = stage;
        entry.flags.name_length = name.len() as u16;
        entry
    }

    #[test]
    fn plans_and_applies_canonical_paths_without_losing_stages() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let root = tempfile::tempdir().expect("root");
        fs::create_dir_all(root.path().join("alpha/beta")).expect("directories");
        fs::write(root.path().join("alpha/beta/file.txt"), b"content").expect("file");

        let mut index = Index::new();
        index.add(entry(r"alpha\beta\file.txt", 0));
        let plans = plan_rewrites(&index, root.path()).expect("plan");
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].new, "alpha/beta/file.txt");
        let repaired = apply_rewrites(index, &plans).expect("apply");
        assert!(repaired.get("alpha/beta/file.txt", 0).is_some());
        assert!(repaired.get(r"alpha\beta\file.txt", 0).is_none());
    }

    #[test]
    fn rejects_a_canonical_collision() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let root = tempfile::tempdir().expect("root");
        fs::create_dir_all(root.path().join("alpha/beta")).expect("directories");
        fs::write(root.path().join("alpha/beta/file.txt"), b"content").expect("file");

        let mut index = Index::new();
        index.add(entry(r"alpha\beta\file.txt", 0));
        index.add(entry("alpha/beta/file.txt", 0));
        let error = plan_rewrites(&index, root.path()).expect_err("collision must fail");
        assert!(error.to_string().contains("already exists"), "{error}");
    }
}
