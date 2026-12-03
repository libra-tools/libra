//! Per-commit filters for `rev-list`.
//!
//! Filters run **before** `--skip` / `--max-count` on the full-path pipeline.
//! That is why BRL-04 eligibility is a whitelist: putting `--merges` (or any
//! other filter) on the date-priority walker with early stop would truncate
//! before filtering and emit fewer than `max_count` matching commits. Filtered
//! and other full-path options stay on `sort_rev_list_commits` (ADR-BRL-02
//! asymmetry vs `log`, which still walks date-priority when ineligible).

use std::{collections::HashMap, path::PathBuf};

use git_internal::{
    hash::ObjectHash,
    internal::object::{commit::Commit, tree::TreeItemMode},
};

use super::{
    RevListArgs,
    rev_list_objects::{
        ObjectWalkBudget, ObjectWalkSource, collect_tree_entries_bounded, object_load_cli_error,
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
    if pathspecs.is_empty() {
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
    let mut filtered = Vec::new();

    for commit in commits {
        if commit_changes_matching_pathspecs(source, &commit, &filters, &shallow, budget)? {
            filtered.push(commit);
        }
    }

    Ok(filtered)
}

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

fn parse_rev_list_date_arg(value: Option<&str>, flag: &str) -> CliResult<Option<i64>> {
    value.map(parse_date).transpose().map_err(|error| {
        CliError::fatal(format!("invalid {flag} date: {error}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(r#"supported formats: YYYY-MM-DD, "N days ago", unix timestamp"#)
    })
}
