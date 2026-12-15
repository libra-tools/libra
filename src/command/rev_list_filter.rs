//! Per-commit filters for `rev-list`.
//!
//! Filters run **before** `--skip` / `--max-count` on the full-path pipeline.
//! That is why BRL-04 eligibility is a whitelist: putting `--merges` (or any
//! other filter) on the date-priority walker with early stop would truncate
//! before filtering and emit fewer than `max_count` matching commits. Filtered
//! and other full-path options stay on `sort_rev_list_commits` (ADR-BRL-02
//! asymmetry vs `log`, which still walks date-priority when ineligible).

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use git_internal::{
    hash::ObjectHash,
    internal::object::{commit::Commit, tree::TreeItemMode},
};

use super::{
    RevListArgs,
    rev_list_objects::{
        HASH_SET_ENTRY_BYTES, ObjectWalkBudget, ObjectWalkSource, collect_tree_entries_bounded,
        object_load_cli_error,
    },
};
use crate::{
    internal::{
        config::{LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict},
        log::date_parser::parse_date,
        shallow::ShallowSet,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        grep_pattern::{
            GrepPatternType, commit_message_for_grep, compile_grep_patterns, resolve_pattern_type,
        },
        util,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ResolvedRevListCounts {
    pub(super) max_count: Option<usize>,
    pub(super) skip: usize,
    pub(super) min_parents: Option<usize>,
    pub(super) max_parents: Option<usize>,
}

/// Parse a `rev-list` count argument according to Git's `strtol_i` grammar
/// (ADR-RL-03 / RL-01): optional leading C whitespace (` `, `\t`, `\n`, `\v`,
/// `\f`, `\r`), optional `+`/`-`, at least one ASCII decimal digit, no trailing
/// characters (including trailing whitespace), and within `i32` range.
pub(super) fn parse_rev_list_count(raw: &str) -> CliResult<i32> {
    let invalid = || {
        CliError::fatal(format!("'{raw}': not an integer"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    };
    let trimmed = raw.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let digits = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    trimmed.parse::<i32>().map_err(|_| invalid())
}

fn parse_last_count(values: &[String]) -> CliResult<Option<i32>> {
    let mut last = None;
    for raw in values {
        last = Some(parse_rev_list_count(raw)?);
    }
    Ok(last)
}

/// Validate every occurrence of `--max-count`/`-n`, `--skip`, `--min-parents`,
/// and `--max-parents` in argv order, then normalize the last occurrence of
/// each option (negative limits mean unlimited; negative `--skip` /
/// `--min-parents` normalize to 0).
pub(super) fn resolve_rev_list_counts(args: &RevListArgs) -> CliResult<ResolvedRevListCounts> {
    let max_count =
        parse_last_count(&args.max_count)?.and_then(|value| (value >= 0).then_some(value as usize));
    let skip = parse_last_count(&args.skip)?.map_or(0, |value| value.max(0) as usize);
    let min_parents = parse_last_count(&args.min_parents)?.map(|value| value.max(0) as usize);
    let max_parents = parse_last_count(&args.max_parents)?
        .and_then(|value| (value >= 0).then_some(value as usize));
    Ok(ResolvedRevListCounts {
        max_count,
        skip,
        min_parents,
        max_parents,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ParentCountFilter {
    pub(super) min: usize,
    pub(super) max: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RevListTimeWindow {
    since: Option<i64>,
    until: Option<i64>,
}

#[derive(Debug)]
pub(super) struct RevListMessageFilter {
    patterns: Vec<crate::utils::grep_pattern::GrepMatcher>,
}

pub(super) fn parent_count_filter(
    args: &RevListArgs,
    counts: &ResolvedRevListCounts,
) -> ParentCountFilter {
    let no_merges = args.no_merges || args.cherry;
    let min = if args.no_min_parents {
        0
    } else {
        counts
            .min_parents
            .unwrap_or(0)
            .max(usize::from(args.merges) * 2)
    };
    let max = if args.no_max_parents {
        None
    } else {
        match (counts.max_parents, no_merges) {
            (Some(explicit), true) => Some(explicit.min(1)),
            (Some(explicit), false) => Some(explicit),
            (None, true) => Some(1),
            (None, false) => None,
        }
    };

    ParentCountFilter { min, max }
}

pub(super) fn rev_list_time_window(args: &RevListArgs) -> CliResult<RevListTimeWindow> {
    Ok(RevListTimeWindow {
        since: parse_rev_list_date_arg(args.since.as_deref(), "--since")?,
        until: parse_rev_list_date_arg(args.until.as_deref(), "--until")?,
    })
}

pub(super) fn rev_list_author_filter(args: &RevListArgs) -> Option<String> {
    args.author.as_ref().map(|pattern| pattern.to_lowercase())
}

pub(super) fn rev_list_committer_filter(args: &RevListArgs) -> Option<String> {
    args.committer
        .as_ref()
        .map(|pattern| pattern.to_lowercase())
}

pub(super) async fn rev_list_message_filter(
    args: &RevListArgs,
) -> CliResult<Option<RevListMessageFilter>> {
    if args.grep.is_empty() {
        return Ok(None);
    }

    let cli = if args.grep_fixed {
        Some(GrepPatternType::Fixed)
    } else if args.grep_extended {
        Some(GrepPatternType::Extended)
    } else if args.grep_perl {
        Some(GrepPatternType::Perl)
    } else if args.grep_basic {
        Some(GrepPatternType::Basic)
    } else {
        None
    };
    let kind = match cli {
        Some(kind) => kind,
        None => {
            let pattern_type = read_rev_list_grep_config("grep.patternType").await?;
            let extended = match read_rev_list_grep_config("grep.extendedRegexp").await? {
                Some(raw) => parse_git_config_bool(&raw),
                None => None,
            };
            resolve_pattern_type(None, pattern_type.as_deref(), extended)
        }
    };

    let patterns = compile_grep_patterns(&args.grep, kind, args.grep_ignore_case)?;

    Ok(Some(RevListMessageFilter { patterns }))
}

async fn read_rev_list_grep_config(key: &'static str) -> CliResult<Option<String>> {
    read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read config '{key}': {error:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint(format!(
                    "repair or unset '{key}', then retry 'libra rev-list'"
                ))
        })
}

pub(super) fn commit_matches_author(commit: &Commit, author_filter: Option<&str>) -> bool {
    signature_matches_filter(&commit.author.name, &commit.author.email, author_filter)
}

pub(super) fn commit_matches_committer(commit: &Commit, committer_filter: Option<&str>) -> bool {
    signature_matches_filter(
        &commit.committer.name,
        &commit.committer.email,
        committer_filter,
    )
}

fn signature_matches_filter(name: &str, email: &str, filter: Option<&str>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    if filter.is_empty() {
        return true;
    }

    let name = name.to_lowercase();
    let email = email.to_lowercase();
    name.contains(filter) || email.contains(filter) || format!("{name} <{email}>").contains(filter)
}

pub(super) fn commit_matches_message(
    commit: &Commit,
    filter: Option<&RevListMessageFilter>,
) -> bool {
    let Some(filter) = filter else {
        return true;
    };

    let message = commit_message_for_grep(&commit.message);
    filter
        .patterns
        .iter()
        .any(|pattern| pattern.is_match(message).unwrap_or(false))
}

const PATHSPEC_FILTER_CONTEXT: &str = "rev-list pathspec filter";

pub(super) fn filter_commits_by_pathspecs<S: ObjectWalkSource>(
    commits: Vec<Commit>,
    pathspecs: &[String],
    source: &S,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<Commit>> {
    if pathspecs.is_empty() || commits.is_empty() {
        return Ok(commits);
    }

    let shallow = ShallowSet::load().map_err(|error| {
        CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
            .with_hint(error.hint())
    })?;
    let filters = pathspecs
        .iter()
        .map(util::to_workdir_path)
        .collect::<Vec<_>>();

    // Default Git history simplification (without `--full-history`):
    // walk commits in topological children-before-parents order from the
    // tips; at any merge commit that is TREESAME (under `filters`) to at
    // least one walked parent, drop the merge and follow ONLY the first
    // TREESAME parent (pruning side branches that did not affect the final
    // tree state).
    let topo = sort_rev_list_commits_topo(commits.clone(), &shallow);
    let mut transient_frame_bytes = 0usize;
    let mut commit_by_id: HashMap<ObjectHash, usize> = HashMap::with_capacity(topo.len());
    let mut tree_cache: HashMap<ObjectHash, FilteredTreeMap> = HashMap::new();
    let mut external_tree_ids: HashMap<ObjectHash, ObjectHash> = HashMap::new();

    let mut has_child: HashSet<ObjectHash> = HashSet::new();
    for commit in &topo {
        for &parent in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
            has_child.insert(parent);
        }
    }

    let mut active: HashSet<ObjectHash> = topo
        .iter()
        .filter(|c| !has_child.contains(&c.id))
        .map(|c| c.id)
        .collect();
    if active.is_empty() {
        // Fallback if a corrupt cycle left no zero-indegree tips.
        active.extend(topo.iter().map(|c| c.id));
    }

    let kept_result: CliResult<HashSet<ObjectHash>> = (|| {
        let index_entry_bytes = HASH_SET_ENTRY_BYTES.saturating_add(std::mem::size_of::<usize>());
        for (idx, commit) in topo.iter().enumerate() {
            budget.charge_frame(index_entry_bytes, PATHSPEC_FILTER_CONTEXT)?;
            transient_frame_bytes = transient_frame_bytes.saturating_add(index_entry_bytes);
            commit_by_id.insert(commit.id, idx);
        }

        let mut kept: HashSet<ObjectHash> = HashSet::new();
        for commit in &topo {
            if !active.contains(&commit.id) {
                continue;
            }
            let walk_parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
            if walk_parents.is_empty() {
                let map = load_filtered_tree_map(
                    source,
                    commit.tree_id,
                    &filters,
                    &mut tree_cache,
                    &mut transient_frame_bytes,
                    budget,
                )?;
                if !map.is_empty() {
                    kept.insert(commit.id);
                }
            } else if walk_parents.len() == 1 {
                let parent_id = walk_parents[0];
                active.insert(parent_id);
                let parent_tree_id = resolve_parent_tree_id(
                    source,
                    parent_id,
                    &topo,
                    &commit_by_id,
                    &mut external_tree_ids,
                    &mut transient_frame_bytes,
                    budget,
                )?;
                let same = if commit.tree_id == parent_tree_id {
                    true
                } else {
                    let _ = load_filtered_tree_map(
                        source,
                        commit.tree_id,
                        &filters,
                        &mut tree_cache,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    let _ = load_filtered_tree_map(
                        source,
                        parent_tree_id,
                        &filters,
                        &mut tree_cache,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    tree_cache.get(&commit.tree_id) == tree_cache.get(&parent_tree_id)
                };
                if !same {
                    kept.insert(commit.id);
                }
            } else {
                // Merge commit: find the first TREESAME parent if any.
                let mut first_treesame_parent: Option<ObjectHash> = None;
                for &parent_id in walk_parents {
                    let parent_tree_id = resolve_parent_tree_id(
                        source,
                        parent_id,
                        &topo,
                        &commit_by_id,
                        &mut external_tree_ids,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    let same = if commit.tree_id == parent_tree_id {
                        true
                    } else {
                        let _ = load_filtered_tree_map(
                            source,
                            commit.tree_id,
                            &filters,
                            &mut tree_cache,
                            &mut transient_frame_bytes,
                            budget,
                        )?;
                        let _ = load_filtered_tree_map(
                            source,
                            parent_tree_id,
                            &filters,
                            &mut tree_cache,
                            &mut transient_frame_bytes,
                            budget,
                        )?;
                        tree_cache.get(&commit.tree_id) == tree_cache.get(&parent_tree_id)
                    };
                    if same {
                        first_treesame_parent = Some(parent_id);
                        break;
                    }
                }
                if let Some(same_parent) = first_treesame_parent {
                    // Prune all other side-branch parents; drop this TREESAME merge.
                    active.insert(same_parent);
                } else {
                    // Commit differs from every parent: keep merge and walk all parents.
                    kept.insert(commit.id);
                    for &parent_id in walk_parents {
                        active.insert(parent_id);
                    }
                }
            }
        }
        Ok(kept)
    })();

    drop(external_tree_ids);
    drop(tree_cache);
    drop(commit_by_id);
    budget.release_frame(transient_frame_bytes);

    let kept = kept_result?;
    Ok(commits
        .into_iter()
        .filter(|commit| kept.contains(&commit.id))
        .collect())
}

#[cfg(test)]
pub(super) fn commit_changes_matching_pathspecs<S: ObjectWalkSource>(
    source: &S,
    commit: &Commit,
    filters: &[PathBuf],
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<bool> {
    let (new_entries, new_frame_bytes) = collect_tree_entries_bounded(
        source,
        &commit.tree_id,
        true,
        budget,
        PATHSPEC_FILTER_CONTEXT,
    )?;
    let (old_entries, old_frame_bytes) = if let Some(parent_id) = shallow
        .parents_for_walk(&commit.id, &commit.parent_commit_ids)
        .first()
    {
        let commit_limit = match budget.commit_read_limit(PATHSPEC_FILTER_CONTEXT) {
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
        if let Err(err) = budget.charge_decoded(loaded_parent.raw_bytes, PATHSPEC_FILTER_CONTEXT) {
            budget.release_frame(new_frame_bytes);
            return Err(err);
        }
        match collect_tree_entries_bounded(
            source,
            &loaded_parent.commit.tree_id,
            true,
            budget,
            PATHSPEC_FILTER_CONTEXT,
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

    let matches = |path: &PathBuf| {
        filters.is_empty()
            || filters
                .iter()
                .any(|filter| util::is_sub_path(path.as_path(), filter))
    };
    let old_map: HashMap<PathBuf, (TreeItemMode, ObjectHash)> = old_entries
        .into_iter()
        .filter(|(path, _, _)| matches(path))
        .map(|(path, mode, oid)| (path, (mode, oid)))
        .collect();
    let new_map: HashMap<PathBuf, (TreeItemMode, ObjectHash)> = new_entries
        .into_iter()
        .filter(|(path, _, _)| matches(path))
        .map(|(path, mode, oid)| (path, (mode, oid)))
        .collect();
    let changed = old_map != new_map;
    drop(old_map);
    drop(new_map);
    budget.release_frame(old_frame_bytes);
    budget.release_frame(new_frame_bytes);
    Ok(changed)
}

const FULL_HISTORY_CONTEXT: &str = "rev-list --full-history";

type FilteredTreeMap = HashMap<PathBuf, (TreeItemMode, ObjectHash)>;

/// Git's `relevant_commit` (`revision.c:524-527`): a commit is relevant unless
/// it is excluded (`UNINTERESTING`) and NOT a `BOTTOM` commit.
pub(super) fn relevant_commit(
    id: &ObjectHash,
    excluded: &HashSet<ObjectHash>,
    bottoms: &HashSet<ObjectHash>,
) -> bool {
    !excluded.contains(id) || bottoms.contains(id)
}

/// Git's `one_relevant_parent` (`revision.c:534-570`):
/// - No parents -> `None`.
/// - Single parent -> that parent (even if uninteresting).
/// - Merge commit -> the unique relevant parent if there is exactly one,
///   otherwise `None` (0 or >= 2 relevant parents).
pub(super) fn one_relevant_parent(
    parents: &[ObjectHash],
    excluded: &HashSet<ObjectHash>,
    bottoms: &HashSet<ObjectHash>,
) -> Option<ObjectHash> {
    if parents.is_empty() {
        return None;
    }
    if parents.len() == 1 {
        return Some(parents[0]);
    }
    let mut relevant = None;
    for &parent in parents {
        if relevant_commit(&parent, excluded, bottoms) {
            if relevant.is_some() {
                return None;
            }
            relevant = Some(parent);
        }
    }
    relevant
}

/// Git's `rewrite_one_1` (`revision.c:4079-4097`): follow TREESAME commits via
/// `one_relevant_parent`, stopping at any uninteresting (`excluded`) commit,
/// non-TREESAME commit, or merge without a single relevant parent. Returns
/// `None` when reaching a TREESAME root commit with no parents (dropping that
/// parent edge). Guarded against corrupt commit cycles via `visited`.
pub(super) fn rewrite_parent_one<'a, F>(
    start: ObjectHash,
    excluded: &HashSet<ObjectHash>,
    bottoms: &HashSet<ObjectHash>,
    treesame: &HashSet<ObjectHash>,
    parents_of: &mut F,
) -> Option<ObjectHash>
where
    F: FnMut(&ObjectHash) -> &'a [ObjectHash],
{
    let mut current = start;
    let mut visited = HashSet::new();
    visited.insert(current);
    loop {
        if excluded.contains(&current) {
            return Some(current);
        }
        if !treesame.contains(&current) {
            return Some(current);
        }
        let parents = parents_of(&current);
        if parents.is_empty() {
            return None;
        }
        let Some(next) = one_relevant_parent(parents, excluded, bottoms) else {
            return Some(current);
        };
        if !visited.insert(next) {
            return Some(current);
        }
        current = next;
    }
}

/// Rewrite all parent edges of a commit using `rewrite_parent_one` and
/// deduplicate while preserving first-seen order (ADR-RL-10 / Git
/// `rewrite_parents`).
pub(super) fn rewrite_commit_parents<'a, F>(
    parents: &[ObjectHash],
    excluded: &HashSet<ObjectHash>,
    bottoms: &HashSet<ObjectHash>,
    treesame: &HashSet<ObjectHash>,
    mut parents_of: F,
) -> Vec<ObjectHash>
where
    F: FnMut(&ObjectHash) -> &'a [ObjectHash],
{
    let mut out = Vec::with_capacity(parents.len());
    for &parent in parents {
        if let Some(rewritten) =
            rewrite_parent_one(parent, excluded, bottoms, treesame, &mut parents_of)
            && !out.contains(&rewritten)
        {
            out.push(rewritten);
        }
    }
    out
}

fn filtered_tree_map_memory_bytes(map: &FilteredTreeMap) -> usize {
    let entries_bytes = map.keys().fold(0usize, |acc, path| {
        acc.saturating_add(
            std::mem::size_of::<(PathBuf, TreeItemMode, ObjectHash)>()
                .saturating_add(path.as_os_str().len())
                .saturating_add(16),
        )
    });
    std::mem::size_of::<ObjectHash>()
        .saturating_add(std::mem::size_of::<FilteredTreeMap>())
        .saturating_add(entries_bytes)
}

fn load_filtered_tree_map<'a, S: ObjectWalkSource>(
    source: &S,
    tree_id: ObjectHash,
    filters: &[PathBuf],
    tree_cache: &'a mut HashMap<ObjectHash, FilteredTreeMap>,
    transient_frame_bytes: &mut usize,
    budget: &mut ObjectWalkBudget,
) -> CliResult<&'a FilteredTreeMap> {
    match tree_cache.entry(tree_id) {
        std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
        std::collections::hash_map::Entry::Vacant(entry) => {
            let (entries, raw_frame_bytes) =
                collect_tree_entries_bounded(source, &tree_id, true, budget, FULL_HISTORY_CONTEXT)?;
            let filtered: FilteredTreeMap = entries
                .into_iter()
                .filter(|(path, _, _)| {
                    filters.is_empty()
                        || filters
                            .iter()
                            .any(|filter| util::is_sub_path(path.as_path(), filter))
                })
                .map(|(path, mode, oid)| (path, (mode, oid)))
                .collect();
            budget.release_frame(raw_frame_bytes);
            let cache_bytes = filtered_tree_map_memory_bytes(&filtered);
            budget.charge_frame(cache_bytes, FULL_HISTORY_CONTEXT)?;
            *transient_frame_bytes = transient_frame_bytes.saturating_add(cache_bytes);
            Ok(entry.insert(filtered))
        }
    }
}

fn resolve_parent_tree_id<S: ObjectWalkSource>(
    source: &S,
    parent_id: ObjectHash,
    commits: &[Commit],
    commit_by_id: &HashMap<ObjectHash, usize>,
    external_tree_ids: &mut HashMap<ObjectHash, ObjectHash>,
    transient_frame_bytes: &mut usize,
    budget: &mut ObjectWalkBudget,
) -> CliResult<ObjectHash> {
    if let Some(&idx) = commit_by_id.get(&parent_id) {
        return Ok(commits[idx].tree_id);
    }
    if let Some(&tree_id) = external_tree_ids.get(&parent_id) {
        return Ok(tree_id);
    }
    let commit_limit = budget.commit_read_limit(FULL_HISTORY_CONTEXT)?;
    let loaded = source
        .load_commit_local(&parent_id, commit_limit)
        .map_err(|error| object_load_cli_error("commit", &parent_id, None, error))?;
    budget.charge_decoded(loaded.raw_bytes, FULL_HISTORY_CONTEXT)?;
    let tree_id = loaded.commit.tree_id;
    let entry_bytes = HASH_SET_ENTRY_BYTES.saturating_add(std::mem::size_of::<ObjectHash>());
    budget.charge_frame(entry_bytes, FULL_HISTORY_CONTEXT)?;
    *transient_frame_bytes = transient_frame_bytes.saturating_add(entry_bytes);
    external_tree_ids.insert(parent_id, tree_id);
    Ok(tree_id)
}

pub(super) type RewrittenParentsMap = HashMap<ObjectHash, Vec<ObjectHash>>;

/// Apply Git's `--full-history` TREESAME commit selection and optional
/// `--parents` rewriting (ADR-RL-10 / RL-15).
///
/// All tree comparisons preserve `(TreeItemMode, ObjectHash)` via
/// `collect_tree_entries_bounded`, all parent walks use
/// `ShallowSet::parents_for_walk`, and all reads & transient tables are
/// charged against the shared `budget`.
#[allow(clippy::too_many_arguments)]
pub(super) fn filter_commits_full_history<S: ObjectWalkSource>(
    commits: Vec<Commit>,
    pathspecs: &[String],
    excluded: &HashSet<ObjectHash>,
    bottoms: &HashSet<ObjectHash>,
    want_rewrite: bool,
    source: &S,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(Vec<Commit>, Option<RewrittenParentsMap>)> {
    if pathspecs.is_empty() {
        return Ok((commits, None));
    }

    let filters = pathspecs
        .iter()
        .map(util::to_workdir_path)
        .collect::<Vec<_>>();
    let mut transient_frame_bytes = 0usize;
    let mut commit_by_id: HashMap<ObjectHash, usize> = HashMap::with_capacity(commits.len());
    let mut tree_cache: HashMap<ObjectHash, FilteredTreeMap> = HashMap::new();
    let mut external_tree_ids: HashMap<ObjectHash, ObjectHash> = HashMap::new();
    let mut treesame: HashSet<ObjectHash> = HashSet::new();

    let work_result: CliResult<(Vec<bool>, Option<RewrittenParentsMap>)> = (|| {
        let index_entry_bytes = HASH_SET_ENTRY_BYTES.saturating_add(std::mem::size_of::<usize>());
        for (idx, commit) in commits.iter().enumerate() {
            budget.charge_frame(index_entry_bytes, FULL_HISTORY_CONTEXT)?;
            transient_frame_bytes = transient_frame_bytes.saturating_add(index_entry_bytes);
            commit_by_id.insert(commit.id, idx);
        }

        let mut keep_flags = Vec::with_capacity(commits.len());
        for commit in &commits {
            let walk_parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
            let (is_treesame, relevant_parent_count) = if walk_parents.is_empty() {
                let map = load_filtered_tree_map(
                    source,
                    commit.tree_id,
                    &filters,
                    &mut tree_cache,
                    &mut transient_frame_bytes,
                    budget,
                )?;
                (map.is_empty(), 0usize)
            } else if walk_parents.len() == 1 {
                let parent_id = walk_parents[0];
                let rel_count = usize::from(relevant_commit(&parent_id, excluded, bottoms));
                let parent_tree_id = resolve_parent_tree_id(
                    source,
                    parent_id,
                    &commits,
                    &commit_by_id,
                    &mut external_tree_ids,
                    &mut transient_frame_bytes,
                    budget,
                )?;
                let same = if commit.tree_id == parent_tree_id {
                    true
                } else {
                    let _ = load_filtered_tree_map(
                        source,
                        commit.tree_id,
                        &filters,
                        &mut tree_cache,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    let _ = load_filtered_tree_map(
                        source,
                        parent_tree_id,
                        &filters,
                        &mut tree_cache,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    tree_cache.get(&commit.tree_id) == tree_cache.get(&parent_tree_id)
                };
                (same, rel_count)
            } else {
                let relevant_parents: Vec<ObjectHash> = walk_parents
                    .iter()
                    .copied()
                    .filter(|parent| relevant_commit(parent, excluded, bottoms))
                    .collect();
                let rel_count = relevant_parents.len();
                let parents_to_compare: &[ObjectHash] = if rel_count > 0 {
                    &relevant_parents
                } else {
                    walk_parents
                };
                let mut same = true;
                for &parent_id in parents_to_compare {
                    let parent_tree_id = resolve_parent_tree_id(
                        source,
                        parent_id,
                        &commits,
                        &commit_by_id,
                        &mut external_tree_ids,
                        &mut transient_frame_bytes,
                        budget,
                    )?;
                    if commit.tree_id != parent_tree_id {
                        let _ = load_filtered_tree_map(
                            source,
                            commit.tree_id,
                            &filters,
                            &mut tree_cache,
                            &mut transient_frame_bytes,
                            budget,
                        )?;
                        let _ = load_filtered_tree_map(
                            source,
                            parent_tree_id,
                            &filters,
                            &mut tree_cache,
                            &mut transient_frame_bytes,
                            budget,
                        )?;
                        if tree_cache.get(&commit.tree_id) != tree_cache.get(&parent_tree_id) {
                            same = false;
                            break;
                        }
                    }
                }
                (same, rel_count)
            };

            if is_treesame {
                budget.charge_frame(HASH_SET_ENTRY_BYTES, FULL_HISTORY_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                treesame.insert(commit.id);
            }
            let keep = !is_treesame || (want_rewrite && relevant_parent_count >= 2);
            keep_flags.push(keep);
        }

        let rewritten_parents = if want_rewrite {
            let mut map = HashMap::new();
            for (commit, &keep) in commits.iter().zip(keep_flags.iter()) {
                if !keep {
                    continue;
                }
                let walk_parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
                let rewritten =
                    rewrite_commit_parents(walk_parents, excluded, bottoms, &treesame, |id| {
                        commit_by_id
                            .get(id)
                            .map(|&idx| {
                                let c = &commits[idx];
                                shallow.parents_for_walk(&c.id, &c.parent_commit_ids)
                            })
                            .unwrap_or(&[])
                    });
                let retained_bytes = HASH_SET_ENTRY_BYTES
                    .saturating_add(std::mem::size_of::<Vec<ObjectHash>>())
                    .saturating_add(
                        rewritten
                            .len()
                            .saturating_mul(std::mem::size_of::<ObjectHash>()),
                    );
                budget.charge_retained(retained_bytes, FULL_HISTORY_CONTEXT)?;
                map.insert(commit.id, rewritten);
            }
            Some(map)
        } else {
            None
        };

        Ok((keep_flags, rewritten_parents))
    })();

    drop(treesame);
    drop(external_tree_ids);
    drop(tree_cache);
    drop(commit_by_id);
    budget.release_frame(transient_frame_bytes);

    let (keep_flags, rewritten_parents) = work_result?;
    let filtered = commits
        .into_iter()
        .zip(keep_flags)
        .filter_map(|(commit, keep)| keep.then_some(commit))
        .collect();
    Ok((filtered, rewritten_parents))
}

pub(super) fn commit_matches_parent_count(commit: &Commit, filter: ParentCountFilter) -> bool {
    let parent_count = commit.parent_commit_ids.len(); // SHALLOW-DISPLAY: recorded parents, not a walk
    parent_count >= filter.min && filter.max.is_none_or(|max| parent_count <= max)
}

pub(super) fn commit_matches_time_window(commit: &Commit, window: RevListTimeWindow) -> bool {
    let commit_ts = i64::try_from(commit.committer.timestamp).unwrap_or(i64::MAX);

    if let Some(since) = window.since
        && commit_ts < since
    {
        return false;
    }
    if let Some(until) = window.until
        && commit_ts > until
    {
        return false;
    }
    true
}

pub(super) fn sort_rev_list_commits(commits: &mut [Commit]) {
    commits.sort_by_key(|commit| std::cmp::Reverse(commit.committer.timestamp));
}

/// Sort commits in Git's `--topo-order` (children before parents, draining
/// parallel branches cleanly via a LIFO stack without interleaving).
pub(super) fn sort_rev_list_commits_topo(
    commits: Vec<Commit>,
    shallow: &ShallowSet,
) -> Vec<Commit> {
    if commits.len() <= 1 {
        return commits;
    }
    let ids: HashSet<ObjectHash> = commits.iter().map(|c| c.id).collect();
    let mut indegree: HashMap<ObjectHash, usize> = commits.iter().map(|c| (c.id, 1)).collect();
    for commit in &commits {
        for &parent in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
            if let Some(count) = indegree.get_mut(&parent) {
                *count += 1;
            }
        }
    }
    let ordered_ids: Vec<ObjectHash> = commits.iter().map(|c| c.id).collect();
    let mut by_id: HashMap<ObjectHash, Commit> = commits.into_iter().map(|c| (c.id, c)).collect();
    let mut stack: Vec<ObjectHash> = ordered_ids
        .into_iter()
        .filter(|id| ids.contains(id) && indegree.get(id).copied() == Some(1))
        .collect();
    stack.reverse();

    let mut ordered = Vec::with_capacity(by_id.len());
    while let Some(id) = stack.pop() {
        let Some(commit) = by_id.remove(&id) else {
            continue;
        };
        for &parent in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
            if let Some(count) = indegree.get_mut(&parent) {
                *count -= 1;
                if *count == 1 {
                    stack.push(parent);
                }
            }
        }
        ordered.push(commit);
    }
    // Preserve any leftover commits in case of a corrupt commit cycle.
    let mut leftovers: Vec<Commit> = by_id.into_values().collect();
    sort_rev_list_commits(&mut leftovers);
    ordered.extend(leftovers);
    ordered
}

fn parse_rev_list_date_arg(value: Option<&str>, flag: &str) -> CliResult<Option<i64>> {
    value.map(parse_date).transpose().map_err(|error| {
        CliError::fatal(format!("invalid {flag} date: {error}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(r#"supported formats: YYYY-MM-DD, "N days ago", unix timestamp"#)
    })
}
