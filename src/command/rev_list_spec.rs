use std::{
    collections::{HashMap, HashSet},
    future::Future,
};

use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use serde::Serialize;

use crate::{
    command::{load_object, log, rev_list_input::RevListInputItem},
    internal::shallow::ShallowSet,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        util::{self, CommitBaseError},
    },
};

const HINT_SEPARATE_PATHS: &str = "use '--' to separate paths from revisions, like this: 'libra rev-list [<revision>...] -- [<file>...]'";
const HINT_MISSING_PATH: &str =
    "use 'libra rev-list -- <path>...' to specify paths that do not exist locally";

/// Outcome of probing whether a positional token parses as a revision expression.
#[derive(Debug)]
pub(super) enum RevProbeResult {
    Valid,
    NotFound,
    Fatal(CliError),
}

#[cfg(debug_assertions)]
fn injected_stat_failure(arg: &str) -> Option<&'static str> {
    if std::env::var("LIBRA_TEST").as_deref() == Ok("1")
        && std::env::var("LIBRA_TEST_REV_LIST_FAIL_STAT").as_deref() == Ok(arg)
    {
        return Some("injected by LIBRA_TEST_REV_LIST_FAIL_STAT");
    }
    None
}

#[cfg(not(debug_assertions))]
fn injected_stat_failure(_arg: &str) -> Option<&'static str> {
    None
}

/// Check whether `arg` exists relative to the process current directory using
/// `symlink_metadata` (does not follow symlinks or read contents). `NotFound`
/// and `NotADirectory` map to `Ok(false)`; any other I/O error fails closed
/// with `LBR-IO-001` (exit 128), matching Git's `check_filename`.
pub(super) fn check_worktree_path_exists(arg: &str) -> CliResult<bool> {
    if let Some(detail) = injected_stat_failure(arg) {
        return Err(CliError::fatal(format!("failed to stat '{arg}': {detail}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
    }
    match std::fs::symlink_metadata(arg) {
        Ok(_) => Ok(true),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(CliError::fatal(format!("failed to stat '{arg}': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)),
    }
}

fn bad_revision_error(arg: &str) -> CliError {
    CliError::fatal(format!("bad revision '{arg}'"))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(129)
}

fn unknown_rev_or_path_error(arg: &str) -> CliError {
    CliError::fatal(format!(
        "ambiguous argument '{arg}': unknown revision or path not in the working tree."
    ))
    .with_stable_code(StableErrorCode::CliInvalidTarget)
    .with_exit_code(129)
    .with_hint(HINT_SEPARATE_PATHS)
}

fn both_rev_and_filename_error(arg: &str) -> CliError {
    CliError::fatal(format!(
        "ambiguous argument '{arg}': both revision and filename"
    ))
    .with_stable_code(StableErrorCode::CliInvalidTarget)
    .with_exit_code(129)
    .with_hint(HINT_SEPARATE_PATHS)
}

fn no_such_path_error(arg: &str) -> CliError {
    CliError::fatal(format!("{arg}: no such path in the working tree."))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(129)
        .with_hint(HINT_MISSING_PATH)
}

fn option_after_path_error(raw: &str) -> CliError {
    CliError::fatal(format!(
        "option '{raw}' must come before non-option arguments"
    ))
    .with_stable_code(StableErrorCode::CliInvalidArguments)
    .with_exit_code(129)
}

async fn probe_commit_endpoint(spec: &str) -> RevProbeResult {
    match util::get_commit_base_typed(spec).await {
        Ok(_) => RevProbeResult::Valid,
        Err(CommitBaseError::InvalidReference(detail))
            if detail.contains("cannot be peeled from ") || detail.contains("tag points to ") =>
        {
            RevProbeResult::Fatal(rev_list_target_error(
                spec,
                CommitBaseError::InvalidReference(detail),
            ))
        }
        Err(CommitBaseError::InvalidReference(_)) => RevProbeResult::NotFound,
        Err(other) => RevProbeResult::Fatal(rev_list_target_error(spec, other)),
    }
}

async fn probe_revision_spec(input: String) -> RevProbeResult {
    match parse_revision_term(&input) {
        RevisionTerm::Include(spec) | RevisionTerm::Exclude(spec) => {
            probe_commit_endpoint(spec).await
        }
        RevisionTerm::Range { start, end } => match probe_commit_endpoint(start).await {
            RevProbeResult::Valid => probe_commit_endpoint(end).await,
            other => other,
        },
        RevisionTerm::Symmetric { left, right } => match probe_commit_endpoint(left).await {
            RevProbeResult::Valid => probe_commit_endpoint(right).await,
            other => other,
        },
    }
}

/// Single-source-of-truth revision/path classifier for `rev-list` (RL-05 / ADR-RL-05 / ADR-RL-06).
///
/// Splits the ordered pre-`--` [`RevListInputItem`] stream into
/// `(ordered_revision_items, implicit_paths)`:
/// - When `saw_dash_dash` is true, every positional before `--` must resolve as
///   a revision (`bad revision '<arg>'` on missing name).
/// - When `saw_dash_dash` is false:
///   - Literal `".."` is treated as a parent-directory path before range parsing.
///   - `^<x>` never falls back to a path (`bad revision '^<x>'` on missing name).
///   - A resolvable revision that also exists in the working tree fails with
///     `ambiguous argument '<arg>': both revision and filename`.
///   - The first unresolvable positional that exists in the working tree enters
///     implicit-path mode; every subsequent positional must exist in the working
///     tree (`<arg>: no such path in the working tree.`), and any subsequent
///     non-global option fails with `option '<raw>' must come before non-option arguments`.
pub(super) async fn classify_rev_list_items<FRev, FutRev, FExists>(
    items: &[RevListInputItem],
    saw_dash_dash: bool,
    mut probe_rev: FRev,
    mut check_exists: FExists,
) -> CliResult<(Vec<RevListInputItem>, Vec<String>)>
where
    FRev: FnMut(String) -> FutRev,
    FutRev: Future<Output = RevProbeResult>,
    FExists: FnMut(&str) -> CliResult<bool>,
{
    let mut revision_items = Vec::new();
    let mut implicit_paths = Vec::new();
    let mut in_implicit_paths = false;

    for item in items {
        if matches!(item, RevListInputItem::DashDash) {
            break;
        }
        if let Some((raw, is_global)) = item.option_info() {
            if in_implicit_paths {
                if !is_global {
                    return Err(option_after_path_error(raw));
                }
            } else {
                revision_items.push(item.clone());
            }
            continue;
        }
        if let RevListInputItem::Spec(arg) = item {
            if saw_dash_dash {
                match probe_rev(arg.clone()).await {
                    RevProbeResult::Valid => {
                        revision_items.push(RevListInputItem::Spec(arg.clone()))
                    }
                    RevProbeResult::NotFound => return Err(bad_revision_error(arg)),
                    RevProbeResult::Fatal(err) => return Err(err),
                }
                continue;
            }

            if in_implicit_paths {
                if check_exists(arg)? {
                    implicit_paths.push(arg.clone());
                } else {
                    return Err(no_such_path_error(arg));
                }
                continue;
            }

            if arg == ".." {
                if check_exists(arg)? {
                    in_implicit_paths = true;
                    implicit_paths.push(arg.clone());
                    continue;
                }
                return Err(unknown_rev_or_path_error(arg));
            }

            if arg.starts_with('^') && arg.len() > 1 {
                match probe_rev(arg.clone()).await {
                    RevProbeResult::Valid => {
                        revision_items.push(RevListInputItem::Spec(arg.clone()))
                    }
                    RevProbeResult::NotFound => return Err(bad_revision_error(arg)),
                    RevProbeResult::Fatal(err) => return Err(err),
                }
                continue;
            }

            match probe_rev(arg.clone()).await {
                RevProbeResult::Valid => {
                    if check_exists(arg)? {
                        return Err(both_rev_and_filename_error(arg));
                    }
                    revision_items.push(RevListInputItem::Spec(arg.clone()));
                }
                RevProbeResult::NotFound => {
                    if check_exists(arg)? {
                        in_implicit_paths = true;
                        implicit_paths.push(arg.clone());
                    } else {
                        return Err(unknown_rev_or_path_error(arg));
                    }
                }
                RevProbeResult::Fatal(err) => return Err(err),
            }
        }
    }

    Ok((revision_items, implicit_paths))
}

/// Classify `rev-list` pre-`--` scanned input items against the live repository
/// and working tree.
pub(super) async fn classify_positional_specs(
    items: &[RevListInputItem],
    saw_dash_dash: bool,
) -> CliResult<(Vec<RevListInputItem>, Vec<String>)> {
    classify_rev_list_items(
        items,
        saw_dash_dash,
        probe_revision_spec,
        check_worktree_path_exists,
    )
    .await
}

pub(super) struct RevListSelection {
    pub(super) input: String,
    pub(super) inputs: Vec<String>,
    pub(super) commits: Vec<Commit>,
    pub(super) sides: HashMap<String, RevListSide>,
    /// The full reachability closure of the EXPLICITLY excluded tips (`^spec`,
    /// the start of `A..B`, `--not` negated tips, and the merge base of `A...B`)
    /// — i.e. the "uninteresting" commits. Used by `--objects` to mark the
    /// objects reachable from the excluded side so they are not re-emitted.
    /// Distinct from commits merely omitted by `--max-count`/`--skip`/`--grep`/
    /// etc., which are NOT here.
    pub(super) excluded: HashSet<String>,
    /// Explicit negative endpoints and symmetric-difference merge bases
    /// (Git's `BOTTOM` commits, used by RL-15 `--full-history` and RL-16
    /// `--ancestry-path`).
    #[allow(dead_code)]
    pub(super) bottoms: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum RevListSide {
    Left,
    Right,
}

pub(super) enum RevisionTerm<'a> {
    Include(&'a str),
    Exclude(&'a str),
    Range { start: &'a str, end: &'a str },
    Symmetric { left: &'a str, right: &'a str },
}

/// Polarity-resolved revision input produced by ordered evaluation of
/// [`RevListInputItem`]s (ADR-RL-06 / RL-06 / RL-07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EvaluatedRevInput {
    Single {
        spec: String,
        negated: bool,
    },
    Symmetric {
        left: String,
        right: String,
        negated: bool,
    },
}

/// Returns the single positive tip when `specs` is exactly one include term
/// (or empty with `default_to_head`, which becomes `HEAD`). Ranges, exclusions,
/// symmetric differences, and multi-tip inputs return `None`.
pub(super) fn single_positive_tip_spec(specs: &[String], default_to_head: bool) -> Option<String> {
    let inputs = normalized_inputs(specs, default_to_head);
    if inputs.len() != 1 {
        return None;
    }
    match parse_revision_term(&inputs[0]) {
        RevisionTerm::Include(spec) => Some(spec.to_string()),
        RevisionTerm::Exclude(_) | RevisionTerm::Range { .. } | RevisionTerm::Symmetric { .. } => {
            None
        }
    }
}

/// Collect reachable commits via the shared date-priority walker (BRL-03 / BRL-04).
///
/// When `max_count` is set, the walk stops after yielding `skip + max_count`
/// commits (parents of those yields are still enqueued). Unlimited walks run to
/// completion so limited output stays a prefix of unlimited output.
pub(super) async fn collect_date_priority_selection(
    tip_spec: &str,
    first_parent: bool,
    skip: usize,
    max_count: Option<usize>,
) -> CliResult<RevListSelection> {
    let tip = resolve_commit(tip_spec).await?;
    let max_yield = max_count.map(|n| skip.saturating_add(n));
    let commits = log::walk_date_priority(vec![tip], None, first_parent, max_yield)?;
    Ok(RevListSelection {
        input: tip_spec.to_string(),
        inputs: vec![tip_spec.to_string()],
        commits,
        sides: HashMap::new(),
        excluded: HashSet::new(),
        bottoms: HashSet::new(),
    })
}

pub(super) async fn resolve_revision_selection(
    evaluated: &[EvaluatedRevInput],
    display_inputs: Vec<String>,
    first_parent: bool,
    no_walk: bool,
) -> CliResult<RevListSelection> {
    let mut included = Vec::<Commit>::new();
    let mut included_ids = HashSet::<String>::new();
    let mut excluded = HashSet::<String>::new();
    let mut bottoms = HashSet::<String>::new();
    let mut sides = HashMap::<String, RevListSide>::new();

    for input in evaluated {
        match input {
            EvaluatedRevInput::Single {
                spec,
                negated: false,
            } => {
                if no_walk {
                    include_tip(spec, &mut included, &mut included_ids).await?
                } else {
                    include_reachable(spec, first_parent, &mut included, &mut included_ids).await?
                }
            }
            EvaluatedRevInput::Single {
                spec,
                negated: true,
            } => {
                let commit_id = resolve_commit(spec).await?;
                bottoms.insert(commit_id.to_string());
                if no_walk {
                    excluded.insert(commit_id.to_string());
                } else {
                    exclude_reachable_from_hash(commit_id, first_parent, &mut excluded).await?;
                }
            }
            EvaluatedRevInput::Symmetric {
                left,
                right,
                negated: false,
            } => {
                let left_commits = reachable_commits(left, first_parent).await?;
                let right_commits = reachable_commits(right, first_parent).await?;
                let left_ids = commit_id_set(&left_commits);
                let right_ids = commit_id_set(&right_commits);
                let common_ids = left_ids
                    .intersection(&right_ids)
                    .cloned()
                    .collect::<HashSet<_>>();
                excluded.extend(common_ids.iter().cloned());
                record_symmetric_bottoms(&left_commits, &right_commits, &common_ids, &mut bottoms);
                insert_commits_with_side(
                    left_commits,
                    RevListSide::Left,
                    &common_ids,
                    &mut included,
                    &mut included_ids,
                    &mut sides,
                );
                insert_commits_with_side(
                    right_commits,
                    RevListSide::Right,
                    &common_ids,
                    &mut included,
                    &mut included_ids,
                    &mut sides,
                );
            }
            EvaluatedRevInput::Symmetric {
                left,
                right,
                negated: true,
            } => {
                let left_id = resolve_commit(left).await?;
                let right_id = resolve_commit(right).await?;
                bottoms.insert(left_id.to_string());
                bottoms.insert(right_id.to_string());
                let left_commits = reachable_commits_from_hash(left_id, first_parent).await?;
                let right_commits = reachable_commits_from_hash(right_id, first_parent).await?;
                let left_ids = commit_id_set(&left_commits);
                let right_ids = commit_id_set(&right_commits);
                let common_ids = left_ids
                    .intersection(&right_ids)
                    .cloned()
                    .collect::<HashSet<_>>();
                if no_walk {
                    excluded.insert(left_id.to_string());
                    excluded.insert(right_id.to_string());
                } else {
                    excluded.extend(left_ids.iter().cloned());
                    excluded.extend(right_ids.iter().cloned());
                }
                for commit in left_commits {
                    let id = commit.id.to_string();
                    if common_ids.contains(&id) && included_ids.insert(id) {
                        included.push(commit);
                    }
                }
            }
        }
    }

    let commits = included
        .into_iter()
        .filter(|commit| !excluded.contains(&commit.id.to_string()))
        .collect::<Vec<_>>();
    let input = display_inputs.join(" ");

    Ok(RevListSelection {
        input,
        inputs: display_inputs,
        commits,
        sides,
        excluded,
        bottoms,
    })
}

fn record_symmetric_bottoms(
    left_commits: &[Commit],
    right_commits: &[Commit],
    common_ids: &HashSet<String>,
    bottoms: &mut HashSet<String>,
) {
    if let Some(first) = left_commits.first() {
        let id = first.id.to_string();
        if common_ids.contains(&id) {
            bottoms.insert(id);
        }
    }
    if let Some(first) = right_commits.first() {
        let id = first.id.to_string();
        if common_ids.contains(&id) {
            bottoms.insert(id);
        }
    }
    for commit in left_commits.iter().chain(right_commits.iter()) {
        if !common_ids.contains(&commit.id.to_string()) {
            for parent in &commit.parent_commit_ids {
                // SHALLOW-DISPLAY: boundary check against already-walked common_ids
                let pid = parent.to_string();
                if common_ids.contains(&pid) {
                    bottoms.insert(pid);
                }
            }
        }
    }
}

fn normalized_inputs(specs: &[String], default_to_head: bool) -> Vec<String> {
    if specs.is_empty() && default_to_head {
        // Bare `rev-list` walks HEAD; but `--all` supplies the ref set as the
        // input, so an empty set there must stay empty (not fall back to HEAD).
        vec!["HEAD".to_string()]
    } else {
        specs.to_vec()
    }
}

pub(super) fn parse_revision_term(input: &str) -> RevisionTerm<'_> {
    if let Some(spec) = input.strip_prefix('^')
        && !spec.is_empty()
    {
        return RevisionTerm::Exclude(spec);
    }
    if let Some((left, right)) = split_range(input, "...") {
        return RevisionTerm::Symmetric {
            left: default_head(left),
            right: default_head(right),
        };
    }
    if let Some((start, end)) = split_range(input, "..") {
        return RevisionTerm::Range {
            start: default_head(start),
            end: default_head(end),
        };
    }
    RevisionTerm::Include(input)
}

fn split_range<'a>(input: &'a str, separator: &str) -> Option<(&'a str, &'a str)> {
    let index = input.find(separator)?;
    let left = &input[..index];
    let right = &input[index + separator.len()..];
    Some((left, right))
}

fn default_head(input: &str) -> &str {
    if input.is_empty() { "HEAD" } else { input }
}

/// `--no-walk`: insert only the tip commit itself, never its ancestors.
async fn include_tip(
    spec: &str,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
) -> CliResult<()> {
    let hash = resolve_commit(spec).await?;
    if included_ids.insert(hash.to_string()) {
        let commit = load_object::<Commit>(&hash).map_err(|error| {
            rev_list_target_error(spec, CommitBaseError::ReadFailure(error.to_string()))
        })?;
        included.push(commit);
    }
    Ok(())
}

async fn include_reachable(
    spec: &str,
    first_parent: bool,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
) -> CliResult<()> {
    insert_commits(
        reachable_commits(spec, first_parent).await?,
        included,
        included_ids,
    );
    Ok(())
}

async fn exclude_reachable_from_hash(
    commit: ObjectHash,
    first_parent: bool,
    excluded: &mut HashSet<String>,
) -> CliResult<()> {
    excluded.extend(
        reachable_commits_from_hash(commit, first_parent)
            .await?
            .into_iter()
            .map(|commit| commit.id.to_string()),
    );
    Ok(())
}

async fn reachable_commits(spec: &str, first_parent: bool) -> CliResult<Vec<Commit>> {
    let commit = resolve_commit(spec).await?;
    reachable_commits_from_hash(commit, first_parent).await
}

async fn reachable_commits_from_hash(
    commit: ObjectHash,
    first_parent: bool,
) -> CliResult<Vec<Commit>> {
    if first_parent {
        first_parent_reachable_commits(commit)
    } else {
        log::get_reachable_commits(commit.to_string(), None).await
    }
}

fn first_parent_reachable_commits(start: ObjectHash) -> CliResult<Vec<Commit>> {
    let mut commits = Vec::new();
    let mut current = Some(start);
    let shallow = ShallowSet::load().map_err(|error| {
        CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(error.hint())
    })?;

    while let Some(commit_id) = current {
        let commit = load_object::<Commit>(&commit_id).map_err(|error| {
            CliError::fatal(format!("storage broken, object not found: {error}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra fsck' to inspect missing history")
        })?;
        current = shallow
            .parents_for_walk(&commit.id, &commit.parent_commit_ids)
            .first()
            .copied();
        commits.push(commit);
    }

    Ok(commits)
}

async fn resolve_commit(spec: &str) -> CliResult<ObjectHash> {
    util::get_commit_base_typed(spec)
        .await
        .map_err(|err| rev_list_target_error(spec, err))
}

fn insert_commits(
    commits: Vec<Commit>,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
) {
    for commit in commits {
        if included_ids.insert(commit.id.to_string()) {
            included.push(commit);
        }
    }
}

fn insert_commits_with_side(
    commits: Vec<Commit>,
    side: RevListSide,
    common_ids: &HashSet<String>,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
    sides: &mut HashMap<String, RevListSide>,
) {
    for commit in commits {
        let id = commit.id.to_string();
        if !common_ids.contains(&id) {
            sides.entry(id.clone()).or_insert(side);
        }
        if included_ids.insert(id) {
            included.push(commit);
        }
    }
}

fn commit_id_set(commits: &[Commit]) -> HashSet<String> {
    commits.iter().map(|commit| commit.id.to_string()).collect()
}

fn rev_list_target_error(spec: &str, error: CommitBaseError) -> CliError {
    match error {
        CommitBaseError::HeadUnborn => CliError::failure(format!(
            "not a valid object name: '{spec}' (HEAD does not point to a commit)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_hint("create a commit before resolving HEAD."),
        CommitBaseError::InvalidReference(detail) => {
            CliError::failure(format!("not a valid object name: '{spec}' ({detail})"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        CommitBaseError::ReadFailure(detail) => {
            CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CommitBaseError::CorruptReference(detail) => {
            CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
    }
}
