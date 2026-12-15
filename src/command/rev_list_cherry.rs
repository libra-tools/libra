use std::{cell::RefCell, collections::HashMap, path::PathBuf, rc::Rc};

use git_internal::{
    Diff,
    hash::ObjectHash,
    internal::object::{commit::Commit, types::ObjectType},
};

use super::{
    RevListArgs,
    rev_list_objects::{
        HASH_SET_ENTRY_BYTES, ObjectWalkBudget, ObjectWalkSource, collect_tree_blobs_bounded,
        object_load_cli_error, pathspec_matches,
    },
    rev_list_spec::RevListSide,
};
use crate::{
    internal::shallow::ShallowSet,
    utils::error::{CliError, CliResult, StableErrorCode},
};

const CHERRY_CONTEXT: &str = "rev-list --cherry";

#[derive(Debug, Clone)]
pub(super) struct RevListSelectedCommit {
    pub(super) commit: Commit,
    pub(super) side: Option<RevListSide>,
    pub(super) cherry_equivalent: bool,
}

pub(super) fn attach_cherry_metadata(
    commits: Vec<Commit>,
    sides: &HashMap<String, RevListSide>,
) -> Vec<RevListSelectedCommit> {
    commits
        .into_iter()
        .map(|commit| {
            let side = sides.get(&commit.id.to_string()).copied();
            RevListSelectedCommit {
                commit,
                side,
                cherry_equivalent: false,
            }
        })
        .collect()
}

pub(super) fn apply_cherry_filters<S: ObjectWalkSource>(
    mut commits: Vec<RevListSelectedCommit>,
    args: &RevListArgs,
    normalized_pathspecs: &[String],
    source: &S,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<RevListSelectedCommit>> {
    if args.cherry_pick || args.cherry_mark || args.cherry {
        let shallow = ShallowSet::load()
            .map_err(|error| rev_list_corrupt_error(error.to_string()).with_hint(error.hint()))?;
        mark_cherry_equivalents_with_source(
            &mut commits,
            normalized_pathspecs,
            source,
            &shallow,
            budget,
        )?;
    }

    if args.cherry_pick && !args.cherry {
        commits.retain(|commit| !commit.cherry_equivalent);
    }

    if args.cherry {
        commits.retain(|commit| commit.side == Some(RevListSide::Right));
    } else if args.left_only {
        commits.retain(|commit| commit.side == Some(RevListSide::Left));
    } else if args.right_only {
        commits.retain(|commit| commit.side == Some(RevListSide::Right));
    }

    Ok(commits)
}

pub(super) fn mark_cherry_equivalents_with_source<S: ObjectWalkSource>(
    commits: &mut [RevListSelectedCommit],
    normalized_pathspecs: &[String],
    source: &S,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let mut signatures: Vec<Option<(RevListSide, ObjectHash)>> = Vec::with_capacity(commits.len());
    let mut sides_by_signature: HashMap<ObjectHash, (bool, bool)> = HashMap::new();
    let mut table_frame_bytes = 0usize;

    for commit in commits.iter() {
        let entry = match commit.side {
            Some(side) => {
                match commit_patch_signature_bounded(
                    &commit.commit,
                    normalized_pathspecs,
                    source,
                    shallow,
                    budget,
                ) {
                    Ok(Some(signature)) => {
                        let patch_id =
                            ObjectHash::from_type_and_data(ObjectType::Blob, signature.as_bytes());
                        let charge = HASH_SET_ENTRY_BYTES.saturating_mul(2);
                        if let Err(err) = budget.charge_frame(charge, CHERRY_CONTEXT) {
                            budget.release_frame(table_frame_bytes);
                            return Err(err);
                        }
                        table_frame_bytes = table_frame_bytes.saturating_add(charge);
                        let flags = sides_by_signature.entry(patch_id).or_insert((false, false));
                        match side {
                            RevListSide::Left => flags.0 = true,
                            RevListSide::Right => flags.1 = true,
                        }
                        Some((side, patch_id))
                    }
                    Ok(None) => None,
                    Err(err) => {
                        budget.release_frame(table_frame_bytes);
                        return Err(err);
                    }
                }
            }
            None => None,
        };
        signatures.push(entry);
    }

    for (commit, signature) in commits.iter_mut().zip(signatures) {
        let Some((_, patch_id)) = signature else {
            continue;
        };
        commit.cherry_equivalent = sides_by_signature
            .get(&patch_id)
            .is_some_and(|&(has_left, has_right)| has_left && has_right);
    }

    budget.release_frame(table_frame_bytes);
    Ok(())
}

fn commit_patch_signature_bounded<S: ObjectWalkSource>(
    commit: &Commit,
    pathspecs: &[String],
    source: &S,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Option<String>> {
    let (new_blobs, new_frame_bytes) =
        collect_tree_blobs_bounded(source, &commit.tree_id, budget, CHERRY_CONTEXT)?;
    let (old_blobs, old_frame_bytes) = if let Some(parent_id) = shallow
        .parents_for_walk(&commit.id, &commit.parent_commit_ids)
        .first()
    {
        let commit_limit = match budget.commit_read_limit(CHERRY_CONTEXT) {
            Ok(limit) => limit,
            Err(err) => {
                budget.release_frame(new_frame_bytes);
                return Err(err);
            }
        };
        let loaded_parent = match source.load_commit_local(parent_id, commit_limit) {
            Ok(loaded) => loaded,
            Err(error) => {
                budget.release_frame(new_frame_bytes);
                return Err(object_load_cli_error("commit", parent_id, None, error));
            }
        };
        if let Err(err) = budget.charge_decoded(loaded_parent.raw_bytes, CHERRY_CONTEXT) {
            budget.release_frame(new_frame_bytes);
            return Err(err);
        }
        match collect_tree_blobs_bounded(
            source,
            &loaded_parent.commit.tree_id,
            budget,
            CHERRY_CONTEXT,
        ) {
            Ok(res) => res,
            Err(err) => {
                budget.release_frame(new_frame_bytes);
                return Err(err);
            }
        }
    } else {
        (Vec::new(), 0)
    };

    let result = {
        let budget_cell = RefCell::new(&mut *budget);
        patch_signature_from_blobs(old_blobs, new_blobs, pathspecs, |hash| {
            load_blob_content_bounded(source, hash, &mut budget_cell.borrow_mut())
        })
    };
    budget.release_frame(old_frame_bytes);
    budget.release_frame(new_frame_bytes);
    result
}

/// Compute the normalized cherry patch-id signature from parent and commit
/// blob lists, scoped to `pathspecs` when non-empty (ADR-RL-09 / RL-13).
/// Returns `Ok(None)` when there are no diffs under `pathspecs`.
pub(super) fn patch_signature_from_blobs<F>(
    old_blobs: Vec<(PathBuf, ObjectHash)>,
    new_blobs: Vec<(PathBuf, ObjectHash)>,
    pathspecs: &[String],
    load_blob: F,
) -> CliResult<Option<String>>
where
    F: Fn(&ObjectHash) -> CliResult<Vec<u8>>,
{
    let old_blobs = filter_blobs_by_pathspecs(old_blobs, pathspecs);
    let new_blobs = filter_blobs_by_pathspecs(new_blobs, pathspecs);

    let diffs = build_diff_items_with_loader(old_blobs, new_blobs, load_blob)?;
    if diffs.is_empty() {
        return Ok(None);
    }
    let mut signatures = diffs
        .into_iter()
        .map(|diff| normalize_diff_for_patch_id(&diff.path, &diff.data))
        .collect::<Vec<_>>();
    signatures.sort();
    Ok(Some(signatures.join("\n")))
}

fn filter_blobs_by_pathspecs(
    blobs: Vec<(PathBuf, ObjectHash)>,
    pathspecs: &[String],
) -> Vec<(PathBuf, ObjectHash)> {
    if pathspecs.is_empty() {
        return blobs;
    }
    blobs
        .into_iter()
        .filter(|(path, _)| {
            let normalized = path.to_string_lossy().replace('\\', "/");
            let trimmed = normalized.strip_prefix("./").unwrap_or(&normalized);
            let trimmed = trimmed.trim_start_matches('/');
            pathspec_matches(trimmed, pathspecs)
        })
        .collect()
}

fn build_diff_items_with_loader<F>(
    old_blobs: Vec<(PathBuf, ObjectHash)>,
    new_blobs: Vec<(PathBuf, ObjectHash)>,
    load_blob: F,
) -> CliResult<Vec<git_internal::diff::DiffItem>>
where
    F: Fn(&ObjectHash) -> CliResult<Vec<u8>>,
{
    let load_error = Rc::new(RefCell::new(None::<CliError>));
    let load_error_for_read = Rc::clone(&load_error);
    let diffs = Diff::diff(old_blobs, new_blobs, Vec::new(), move |_path, hash| {
        if load_error_for_read.borrow().is_some() {
            return Vec::new();
        }
        match load_blob(hash) {
            Ok(content) => content,
            Err(error) => {
                record_diff_error(&load_error_for_read, error);
                Vec::new()
            }
        }
    });

    if let Some(error) = load_error.borrow_mut().take() {
        return Err(error);
    }

    Ok(diffs)
}

fn load_blob_content_bounded<S: ObjectWalkSource>(
    source: &S,
    hash: &ObjectHash,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<u8>> {
    let blob_limit = budget.blob_read_limit(CHERRY_CONTEXT)?;
    let data = source
        .load_blob_local(hash, blob_limit)
        .map_err(|error| object_load_cli_error("blob", hash, None, error))?;
    budget.charge_decoded(data.len(), CHERRY_CONTEXT)?;
    Ok(data)
}

fn record_diff_error(slot: &Rc<RefCell<Option<CliError>>>, error: CliError) {
    let mut slot = slot.borrow_mut();
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn normalize_diff_for_patch_id(path: &str, diff: &str) -> String {
    let mut normalized = String::new();
    normalized.push_str(path);
    normalized.push('\n');

    for line in diff.lines() {
        if line.starts_with("diff --git ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
        {
            continue;
        }
        if line.starts_with("@@ ") {
            normalized.push_str("@@\n");
            continue;
        }
        normalized.push_str(line);
        normalized.push('\n');
    }

    normalized
}

fn rev_list_corrupt_error(message: String) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::RepoCorrupt)
}
