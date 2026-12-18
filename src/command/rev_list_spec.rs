use std::{
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    future::Future,
    sync::{Arc, Mutex},
};

use git_internal::{
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{
            commit::Commit,
            tree::{TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};
use serde::Serialize;

use super::rev_list_objects::{
    HASH_SET_ENTRY_BYTES, MAX_OBJECT_WALK_DEPTH, MAX_TAG_PEEL_DEPTH, ObjectWalkBudget,
    ObjectWalkSource, PendingObject, PendingObjectKind, UninterestingObject, commit_memory_bytes,
    expected_type_mismatch_error, is_missing_object_error, object_load_cli_error,
    pending_object_memory_bytes, string_set_entry_bytes, tree_items_memory_bytes,
    uninteresting_object_memory_bytes,
};
use crate::{
    command::rev_list_input::RevListInputItem,
    internal::{head::Head, shallow::ShallowSet},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        path,
        util::{self, CommitBaseError},
    },
};

const REV_LIST_COMMIT_CONTEXT: &str = "rev-list";

#[cfg(debug_assertions)]
static REV_LIST_COMMITS_LOADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_rev_list_commit_loaded() {
    #[cfg(debug_assertions)]
    {
        REV_LIST_COMMITS_LOADED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn reset_rev_list_debug_counters() {
    #[cfg(debug_assertions)]
    {
        REV_LIST_COMMITS_LOADED.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Writes the debug commit-load counter when `resolve_rev_list` returns so
/// bounded date-priority walk tests can assert exact fixture load counts via
/// `LIBRA_TEST_LOG_COMMITS_LOADED_PATH`.
pub(super) struct RevListDebugHookGuard;

impl Drop for RevListDebugHookGuard {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        {
            if let Ok(path) = std::env::var("LIBRA_TEST_LOG_COMMITS_LOADED_PATH") {
                let count = REV_LIST_COMMITS_LOADED.load(std::sync::atomic::Ordering::Relaxed);
                let _ = std::fs::write(path, count.to_string());
            }
        }
    }
}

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

#[cfg(windows)]
fn is_missing_worktree_path_error(err: &std::io::Error) -> bool {
    // ERROR_INVALID_NAME, ERROR_BAD_PATHNAME, ERROR_FILENAME_EXCED_RANGE
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::InvalidFilename
    ) || matches!(err.raw_os_error(), Some(123 | 161 | 206))
}

#[cfg(not(windows))]
fn is_missing_worktree_path_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Check whether `arg` exists relative to the process current directory using
/// `symlink_metadata` (does not follow symlinks or read contents). `NotFound`
/// and `NotADirectory` map to `Ok(false)`, and on Windows invalid path-name
/// errors from revision-like arguments also map to `Ok(false)`; any other I/O
/// error fails closed with `LBR-IO-001` (exit 128), matching Git's
/// `check_filename`.
pub(super) fn check_worktree_path_exists(arg: &str) -> CliResult<bool> {
    if let Some(detail) = injected_stat_failure(arg) {
        return Err(CliError::fatal(format!("failed to stat '{arg}': {detail}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
    }
    match std::fs::symlink_metadata(arg) {
        Ok(_) => Ok(true),
        Err(err) if is_missing_worktree_path_error(&err) => Ok(false),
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

async fn probe_object_endpoint(
    spec: &str,
    shared_budget: &Arc<Mutex<ObjectWalkBudget>>,
) -> RevProbeResult {
    let limits = {
        let budget = shared_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        budget.spec_read_limits(REV_LIST_COMMIT_CONTEXT)
    };
    let (tag_limit, commit_limit, tree_limit, remaining) = match limits {
        Ok(limits) => limits,
        Err(err) => return RevProbeResult::Fatal(err),
    };
    match util::resolve_object_spec_bounded_with_limits_typed(
        spec,
        tag_limit,
        commit_limit,
        tree_limit,
        remaining,
    )
    .await
    {
        Ok((_, decoded_bytes)) => {
            let mut budget = shared_budget
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(err) = budget.charge_decoded(decoded_bytes, REV_LIST_COMMIT_CONTEXT) {
                return RevProbeResult::Fatal(err);
            }
            RevProbeResult::Valid
        }
        Err(CommitBaseError::InvalidReference(_)) => RevProbeResult::NotFound,
        Err(other) => RevProbeResult::Fatal(rev_list_target_error(spec, other)),
    }
}

async fn probe_commit_endpoint(
    spec: &str,
    shared_budget: &Arc<Mutex<ObjectWalkBudget>>,
) -> RevProbeResult {
    let limits = {
        let budget = shared_budget
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        budget.spec_read_limits(REV_LIST_COMMIT_CONTEXT)
    };
    let (tag_limit, commit_limit, tree_limit, remaining) = match limits {
        Ok(limits) => limits,
        Err(err) => return RevProbeResult::Fatal(err),
    };
    match util::get_commit_base_bounded_with_limits_typed(
        spec,
        tag_limit,
        commit_limit,
        tree_limit,
        remaining,
    )
    .await
    {
        Ok((_, decoded_bytes)) => {
            let mut budget = shared_budget
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Err(err) = budget.charge_decoded(decoded_bytes, REV_LIST_COMMIT_CONTEXT) {
                return RevProbeResult::Fatal(err);
            }
            RevProbeResult::Valid
        }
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

async fn probe_revision_spec(
    input: String,
    shared_budget: Arc<Mutex<ObjectWalkBudget>>,
) -> RevProbeResult {
    match parse_revision_term(&input) {
        RevisionTerm::Include(spec) | RevisionTerm::Exclude(spec) => {
            probe_object_endpoint(spec, &shared_budget).await
        }
        RevisionTerm::Range { start, end } => {
            match probe_object_endpoint(start, &shared_budget).await {
                RevProbeResult::Valid => probe_object_endpoint(end, &shared_budget).await,
                other => other,
            }
        }
        RevisionTerm::Symmetric { left, right } => {
            match probe_commit_endpoint(left, &shared_budget).await {
                RevProbeResult::Valid => probe_commit_endpoint(right, &shared_budget).await,
                other => other,
            }
        }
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
/// and working tree under the shared [`ObjectWalkBudget`].
pub(super) async fn classify_positional_specs(
    items: &[RevListInputItem],
    saw_dash_dash: bool,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(Vec<RevListInputItem>, Vec<String>)> {
    let shared_budget = Arc::new(Mutex::new(budget.clone()));
    let budget_for_probe = Arc::clone(&shared_budget);
    let result = classify_rev_list_items(
        items,
        saw_dash_dash,
        move |input| probe_revision_spec(input, Arc::clone(&budget_for_probe)),
        check_worktree_path_exists,
    )
    .await;
    *budget = shared_budget
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    result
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
    pub(super) bottoms: HashSet<String>,
    /// Positive non-commit objects (tags, trees, blobs) queued from CLI
    /// endpoints and `--indexed-objects` in command-line order (RL-09 / RL-10).
    pub(super) pending_objects: Vec<PendingObject>,
    /// Negative non-commit objects (`^<tree>`, `^<blob>`, `^<tag>`,
    /// `--not --indexed-objects`) whose closures are marked uninteresting (RL-09 / RL-10).
    pub(super) uninteresting_objects: Vec<UninterestingObject>,
    /// Commits explicitly provided on the command line (including commits
    /// reached by peeling provided tag objects), exempt from `--filter` unless
    /// `--filter-provided-objects` is set (RL-12 / ADR-RL-08).
    pub(super) provided_commits: HashSet<ObjectHash>,
    /// Active-frame byte charge held on the shared [`ObjectWalkBudget`] for
    /// `pending_objects` and `uninteresting_objects`, released right before
    /// `ObjectWalkState::new` converts them into retained bytes.
    pub(super) pending_frame_bytes: usize,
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
/// [`RevListInputItem`]s (ADR-RL-06 / RL-06 / RL-07 / RL-10).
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
    IndexedObjects {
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

/// Extract the object name/path for a non-commit CLI spec (ADR-RL-07 / RL-09):
/// - `<rev>:<path>` -> `<path>` (trailing `/` trimmed)
/// - `:<path>` / `:<n>:<path>` -> repo-relative `<path>`
/// - `<rev>^{tree}`, raw OIDs, etc. -> `""`
fn pending_path_from_spec(spec: &str) -> String {
    if let Some(rest) = spec.strip_prefix(':') {
        if rest.starts_with('/') {
            return String::new();
        }
        let bytes = rest.as_bytes();
        let path_part = if bytes.len() >= 2
            && bytes[0].is_ascii_digit()
            && bytes[0] <= b'3'
            && bytes[1] == b':'
        {
            &rest[2..]
        } else {
            rest
        };
        return util::repo_relative_spec_path(path_part)
            .unwrap_or_else(|_| path_part.to_string())
            .trim_end_matches('/')
            .to_string();
    }
    if let Some((_rev, tree_path)) = util::split_tree_path_spec(spec) {
        return tree_path.trim_end_matches('/').to_string();
    }
    String::new()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolvedTarget {
    Commit(ObjectHash),
    Tree(ObjectHash, String),
    Blob(ObjectHash, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedEndpoint {
    /// Tag objects traversed along the peel chain from outermost to innermost,
    /// each paired with its stored `tag <name>` header.
    pub(super) tags: Vec<(ObjectHash, String)>,
    pub(super) target: ResolvedTarget,
    /// Transient active-frame charge for `tags`, released once transferred.
    pub(super) tags_frame_bytes: usize,
}

/// Peel an already-resolved endpoint OID through annotated tags using header-only
/// streaming type probes (never materializing blob/tree payloads) and bounded
/// tag reads charged against `budget`.
pub(super) fn peel_object_endpoint_with_budget<S: ObjectWalkSource>(
    source: &S,
    initial_oid: ObjectHash,
    spec: &str,
    budget: &mut ObjectWalkBudget,
) -> CliResult<ResolvedEndpoint> {
    let mut current = initial_oid;
    let mut expected_from_tag: Option<ObjectType> = None;
    let mut tags = Vec::new();
    let mut tags_frame_bytes = 0usize;
    let mut visited_tags = HashSet::new();

    for _ in 0..MAX_TAG_PEEL_DEPTH {
        let tag_limit = budget.tag_read_limit(REV_LIST_COMMIT_CONTEXT)?;
        let obj_type = source
            .probe_object_type_local(&current, tag_limit)
            .map_err(|error| object_load_cli_error("object", &current, Some(spec), error))?;
        if let Some(expected) = expected_from_tag
            && obj_type != expected
        {
            budget.release_frame(tags_frame_bytes);
            return Err(expected_type_mismatch_error(&current, expected, obj_type));
        }
        match obj_type {
            ObjectType::Tag => {
                if !visited_tags.insert(current) {
                    budget.release_frame(tags_frame_bytes);
                    return Err(CliError::fatal(format!(
                        "tag cycle detected while peeling '{spec}' at {current}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
                let loaded_tag = source
                    .load_tag_local(&current, tag_limit)
                    .map_err(|error| {
                        budget.release_frame(tags_frame_bytes);
                        object_load_cli_error("tag", &current, Some(spec), error)
                    })?;
                if let Err(err) =
                    budget.charge_decoded(loaded_tag.raw_bytes, REV_LIST_COMMIT_CONTEXT)
                {
                    budget.release_frame(tags_frame_bytes);
                    return Err(err);
                }
                let next = loaded_tag.tag.object_hash;
                expected_from_tag = Some(loaded_tag.tag.object_type);
                let tag_bytes = std::mem::size_of::<(ObjectHash, String)>()
                    .saturating_add(loaded_tag.tag.tag_name.len());
                if let Err(err) = budget.charge_frame(tag_bytes, REV_LIST_COMMIT_CONTEXT) {
                    budget.release_frame(tags_frame_bytes);
                    return Err(err);
                }
                tags_frame_bytes = tags_frame_bytes.saturating_add(tag_bytes);
                tags.push((current, loaded_tag.tag.tag_name));
                current = next;
            }
            ObjectType::Commit => {
                return Ok(ResolvedEndpoint {
                    tags,
                    target: ResolvedTarget::Commit(current),
                    tags_frame_bytes,
                });
            }
            ObjectType::Tree => {
                return Ok(ResolvedEndpoint {
                    tags,
                    target: ResolvedTarget::Tree(current, pending_path_from_spec(spec)),
                    tags_frame_bytes,
                });
            }
            ObjectType::Blob => {
                return Ok(ResolvedEndpoint {
                    tags,
                    target: ResolvedTarget::Blob(current, pending_path_from_spec(spec)),
                    tags_frame_bytes,
                });
            }
            other => {
                budget.release_frame(tags_frame_bytes);
                return Err(CliError::fatal(format!(
                    "unsupported object type '{other}' for '{spec}' ({current})"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
        }
    }

    budget.release_frame(tags_frame_bytes);
    Err(CliError::fatal(format!(
        "tag peel depth exceeded {MAX_TAG_PEEL_DEPTH} while resolving '{spec}'"
    ))
    .with_stable_code(StableErrorCode::RepoCorrupt)
    .with_exit_code(128))
}

async fn resolve_object_endpoint(
    spec: &str,
    storage: &ClientStorage,
    budget: &mut ObjectWalkBudget,
) -> CliResult<ResolvedEndpoint> {
    let (tag_limit, commit_limit, tree_limit, remaining) =
        budget.spec_read_limits(REV_LIST_COMMIT_CONTEXT)?;
    let (initial_oid, decoded_bytes) = util::resolve_object_spec_bounded_with_limits_typed(
        spec,
        tag_limit,
        commit_limit,
        tree_limit,
        remaining,
    )
    .await
    .map_err(|err| rev_list_target_error(spec, err))?;
    budget.charge_decoded(decoded_bytes, REV_LIST_COMMIT_CONTEXT)?;
    peel_object_endpoint_with_budget(storage, initial_oid, spec, budget)
}

/// Resolve an explicit `--ancestry-path=<commit>` anchor using bounded spec
/// resolution and bounded tag peeling under `budget` (RL-16 / ADR-RL-11).
///
/// Missing, empty, ambiguous, unborn, or non-commit targets fail with Git's
/// E-type diagnostic (`error: could not get commit for --ancestry-path argument <spec>`,
/// `LBR-CLI-003`, exit 129); I/O, corrupt, and budget errors fail closed.
pub(super) async fn resolve_ancestry_path_anchor(
    spec: &str,
    storage: &ClientStorage,
    budget: &mut ObjectWalkBudget,
) -> CliResult<ObjectHash> {
    let bad_anchor = || {
        CliError::failure(format!(
            "could not get commit for --ancestry-path argument {spec}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(129)
    };
    if spec.is_empty() {
        return Err(bad_anchor());
    }
    let (tag_limit, commit_limit, tree_limit, remaining) =
        budget.spec_read_limits(REV_LIST_COMMIT_CONTEXT)?;
    let (initial_oid, decoded_bytes) = match util::resolve_object_spec_bounded_with_limits_typed(
        spec,
        tag_limit,
        commit_limit,
        tree_limit,
        remaining,
    )
    .await
    {
        Ok(res) => res,
        Err(
            CommitBaseError::InvalidReference(_)
            | CommitBaseError::HeadUnborn
            | CommitBaseError::Ambiguous { .. },
        ) => return Err(bad_anchor()),
        Err(other) => return Err(rev_list_target_error(spec, other)),
    };
    budget.charge_decoded(decoded_bytes, REV_LIST_COMMIT_CONTEXT)?;
    let endpoint = peel_object_endpoint_with_budget(storage, initial_oid, spec, budget)?;
    budget.release_frame(endpoint.tags_frame_bytes);
    match endpoint.target {
        ResolvedTarget::Commit(commit_id) => Ok(commit_id),
        ResolvedTarget::Tree(_, _) | ResolvedTarget::Blob(_, _) => Err(bad_anchor()),
    }
}

const ANCESTRY_PATH_CONTEXT: &str = "rev-list --ancestry-path";

/// Filter walked `commits` (`included \ excluded`) according to Git's
/// `--ancestry-path[=<commit>]` in-walk reachability semantics (RL-16 /
/// ADR-RL-11 / `revision.c:1187-1213, 1348-1401`).
///
/// Retains commits in `commits` that are either:
/// 1. Descendants of any commit in `anchors` along walked parent chains
///    (`ShallowSet::parents_for_walk`), OR
/// 2. Anchors present in `commits` and their ancestors reachable within
///    `commits` via walked parent edges.
///
/// Anchors outside `commits` never pull in their ancestors (e.g.
/// `--ancestry-path=B C` and `--ancestry-path=xbc B` both yield empty).
/// Returns `(kept_commits, dropped_commit_ids)` while bounding all transient
/// data structures against `budget`.
pub(super) fn filter_commits_by_ancestry_path(
    commits: Vec<Commit>,
    anchors: &HashSet<ObjectHash>,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(Vec<Commit>, Vec<ObjectHash>)> {
    if commits.is_empty() || anchors.is_empty() {
        let dropped = commits.into_iter().map(|c| c.id).collect();
        return Ok((Vec::new(), dropped));
    }

    let mut transient_frame_bytes = 0usize;
    let mut commit_by_id: HashMap<ObjectHash, usize> = HashMap::with_capacity(commits.len());
    let mut children_of: HashMap<ObjectHash, Vec<usize>> = HashMap::new();
    let mut kept: HashSet<ObjectHash> = HashSet::new();

    let work_result: CliResult<()> = (|| {
        let idx_entry_bytes = HASH_SET_ENTRY_BYTES.saturating_add(std::mem::size_of::<usize>());
        for (idx, commit) in commits.iter().enumerate() {
            budget.charge_frame(idx_entry_bytes, ANCESTRY_PATH_CONTEXT)?;
            transient_frame_bytes = transient_frame_bytes.saturating_add(idx_entry_bytes);
            commit_by_id.insert(commit.id, idx);
        }

        for (idx, commit) in commits.iter().enumerate() {
            for &parent in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
                let mut charge = std::mem::size_of::<usize>();
                if !children_of.contains_key(&parent) {
                    charge = charge
                        .saturating_add(HASH_SET_ENTRY_BYTES)
                        .saturating_add(std::mem::size_of::<Vec<usize>>());
                }
                budget.charge_frame(charge, ANCESTRY_PATH_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(charge);
                children_of.entry(parent).or_default().push(idx);
            }
        }

        // Direction 1: visited anchors and their ancestors within `commits`.
        let mut anc_queue: VecDeque<usize> = VecDeque::new();
        let mut anc_queue_bytes = 0usize;
        let q_idx_bytes = std::mem::size_of::<usize>();
        for &anchor in anchors {
            if let Some(&idx) = commit_by_id.get(&anchor)
                && kept.insert(anchor)
            {
                budget.charge_frame(HASH_SET_ENTRY_BYTES, ANCESTRY_PATH_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                budget.charge_frame(q_idx_bytes, ANCESTRY_PATH_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(q_idx_bytes);
                anc_queue_bytes = anc_queue_bytes.saturating_add(q_idx_bytes);
                anc_queue.push_back(idx);
            }
        }
        while let Some(idx) = anc_queue.pop_front() {
            budget.release_frame(q_idx_bytes);
            transient_frame_bytes = transient_frame_bytes.saturating_sub(q_idx_bytes);
            anc_queue_bytes = anc_queue_bytes.saturating_sub(q_idx_bytes);
            for &parent in
                shallow.parents_for_walk(&commits[idx].id, &commits[idx].parent_commit_ids)
            {
                if let Some(&p_idx) = commit_by_id.get(&parent)
                    && kept.insert(parent)
                {
                    budget.charge_frame(HASH_SET_ENTRY_BYTES, ANCESTRY_PATH_CONTEXT)?;
                    transient_frame_bytes =
                        transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                    budget.charge_frame(q_idx_bytes, ANCESTRY_PATH_CONTEXT)?;
                    transient_frame_bytes = transient_frame_bytes.saturating_add(q_idx_bytes);
                    anc_queue_bytes = anc_queue_bytes.saturating_add(q_idx_bytes);
                    anc_queue.push_back(p_idx);
                }
            }
        }
        drop(anc_queue);
        if anc_queue_bytes > 0 {
            budget.release_frame(anc_queue_bytes);
            transient_frame_bytes = transient_frame_bytes.saturating_sub(anc_queue_bytes);
        }

        // Direction 2: descendants of any anchor within `commits`.
        let mut desc_seen: HashSet<ObjectHash> = HashSet::new();
        let mut desc_queue: VecDeque<ObjectHash> = VecDeque::new();
        let q_oid_bytes = std::mem::size_of::<ObjectHash>();
        for &anchor in anchors {
            if desc_seen.insert(anchor) {
                budget.charge_frame(HASH_SET_ENTRY_BYTES, ANCESTRY_PATH_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                budget.charge_frame(q_oid_bytes, ANCESTRY_PATH_CONTEXT)?;
                transient_frame_bytes = transient_frame_bytes.saturating_add(q_oid_bytes);
                desc_queue.push_back(anchor);
            }
        }
        while let Some(node) = desc_queue.pop_front() {
            budget.release_frame(q_oid_bytes);
            transient_frame_bytes = transient_frame_bytes.saturating_sub(q_oid_bytes);
            if let Some(children) = children_of.get(&node) {
                for &child_idx in children {
                    let child_id = commits[child_idx].id;
                    if kept.insert(child_id) {
                        budget.charge_frame(HASH_SET_ENTRY_BYTES, ANCESTRY_PATH_CONTEXT)?;
                        transient_frame_bytes =
                            transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                    }
                    if desc_seen.insert(child_id) {
                        budget.charge_frame(HASH_SET_ENTRY_BYTES, ANCESTRY_PATH_CONTEXT)?;
                        transient_frame_bytes =
                            transient_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
                        budget.charge_frame(q_oid_bytes, ANCESTRY_PATH_CONTEXT)?;
                        transient_frame_bytes = transient_frame_bytes.saturating_add(q_oid_bytes);
                        desc_queue.push_back(child_id);
                    }
                }
            }
        }
        Ok(())
    })();

    let mut kept_commits = Vec::new();
    let mut dropped_ids = Vec::new();
    if work_result.is_ok() {
        for commit in commits {
            if kept.contains(&commit.id) {
                kept_commits.push(commit);
            } else {
                dropped_ids.push(commit.id);
            }
        }
    }

    drop(kept);
    drop(children_of);
    drop(commit_by_id);
    budget.release_frame(transient_frame_bytes);

    work_result?;
    Ok((kept_commits, dropped_ids))
}

const INDEXED_OBJECTS_CONTEXT: &str = "rev-list --indexed-objects";

/// Iteratively collect all tree OIDs reachable from `head_oid`'s commit tree
/// with explicit depth, entry, memory, per-object byte, and active-ancestor
/// cycle bounds charged against the shared `budget`. Returns `(trees, frame_bytes)`
/// where `frame_bytes` is the transient active-frame charge held for `trees`.
/// Genuinely missing (`ObjectNotFound`) HEAD commits or subtrees stop descent
/// cleanly; corrupt, unreadable, or oversized commits/trees fail closed.
pub(super) fn collect_head_tree_closure_with_budget<S: ObjectWalkSource>(
    source: &S,
    head_oid: ObjectHash,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(HashSet<ObjectHash>, usize)> {
    struct HeadTreeFrame {
        tree_id: ObjectHash,
        prefix: String,
        items: Vec<TreeItem>,
        next_idx: usize,
        charged_bytes: usize,
    }

    let commit_limit = budget.commit_read_limit(INDEXED_OBJECTS_CONTEXT)?;
    let loaded_head = match source.load_commit_local(&head_oid, commit_limit) {
        Ok(loaded) => loaded,
        Err(err) if is_missing_object_error(&err) => return Ok((HashSet::new(), 0)),
        Err(err) => {
            return Err(object_load_cli_error(
                "commit",
                &head_oid,
                Some("HEAD"),
                err,
            ));
        }
    };
    budget.charge_decoded(loaded_head.raw_bytes, INDEXED_OBJECTS_CONTEXT)?;
    let head_commit = loaded_head.commit;

    let mut trees = HashSet::new();
    let mut trees_frame_bytes = 0usize;
    let root_limit = budget.tree_read_limit(INDEXED_OBJECTS_CONTEXT)?;
    let loaded_root = match source.load_tree_local(&head_commit.tree_id, root_limit) {
        Ok(loaded) => loaded,
        Err(err) if is_missing_object_error(&err) => return Ok((trees, trees_frame_bytes)),
        Err(err) => {
            return Err(object_load_cli_error(
                "tree",
                &head_commit.tree_id,
                Some("HEAD"),
                err,
            ));
        }
    };
    budget.charge_decoded(loaded_root.raw_bytes, INDEXED_OBJECTS_CONTEXT)?;
    budget.charge_frame(HASH_SET_ENTRY_BYTES, INDEXED_OBJECTS_CONTEXT)?;
    trees_frame_bytes = trees_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
    trees.insert(head_commit.tree_id);

    let root_frame_bytes = std::mem::size_of::<HeadTreeFrame>()
        .saturating_add(tree_items_memory_bytes(&loaded_root.tree.tree_items))
        .saturating_add(HASH_SET_ENTRY_BYTES);
    budget.charge_frame(root_frame_bytes, INDEXED_OBJECTS_CONTEXT)?;

    let mut active_ancestors = HashSet::new();
    active_ancestors.insert(head_commit.tree_id);
    let mut stack = vec![HeadTreeFrame {
        tree_id: head_commit.tree_id,
        prefix: String::new(),
        items: loaded_root.tree.tree_items,
        next_idx: 0,
        charged_bytes: root_frame_bytes,
    }];

    while let Some(frame) = stack.last_mut() {
        if frame.next_idx >= frame.items.len() {
            if let Some(finished) = stack.pop() {
                budget.release_frame(finished.charged_bytes);
                active_ancestors.remove(&finished.tree_id);
            }
            continue;
        }
        budget.charge_entry(INDEXED_OBJECTS_CONTEXT)?;
        let (item_id, item_mode, child_path) = {
            let item = &frame.items[frame.next_idx];
            let child_path = if item.mode == TreeItemMode::Tree {
                if frame.prefix.is_empty() {
                    item.name.clone()
                } else {
                    format!("{}/{}", frame.prefix, item.name)
                }
            } else {
                String::new()
            };
            let info = (item.id, item.mode, child_path);
            frame.next_idx += 1;
            info
        };

        if item_mode == TreeItemMode::Tree {
            if active_ancestors.contains(&item_id) {
                return Err(CliError::fatal(format!(
                    "cycle detected in tree object {item_id} at '{child_path}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
            if trees.contains(&item_id) {
                continue;
            }
            if stack.len() > MAX_OBJECT_WALK_DEPTH {
                return Err(CliError::fatal(format!(
                    "tree nesting depth at '{child_path}' exceeds maximum allowed depth ({MAX_OBJECT_WALK_DEPTH})"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
            let sub_limit = budget.tree_read_limit(INDEXED_OBJECTS_CONTEXT)?;
            let loaded_sub = match source.load_tree_local(&item_id, sub_limit) {
                Ok(loaded) => loaded,
                Err(err) if is_missing_object_error(&err) => continue,
                Err(err) => {
                    return Err(object_load_cli_error(
                        "tree",
                        &item_id,
                        Some(child_path.as_str()),
                        err,
                    ));
                }
            };
            budget.charge_decoded(loaded_sub.raw_bytes, INDEXED_OBJECTS_CONTEXT)?;
            budget.charge_frame(HASH_SET_ENTRY_BYTES, INDEXED_OBJECTS_CONTEXT)?;
            trees_frame_bytes = trees_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
            let frame_bytes = std::mem::size_of::<HeadTreeFrame>()
                .saturating_add(child_path.len())
                .saturating_add(tree_items_memory_bytes(&loaded_sub.tree.tree_items))
                .saturating_add(HASH_SET_ENTRY_BYTES);
            budget.charge_frame(frame_bytes, INDEXED_OBJECTS_CONTEXT)?;
            trees.insert(item_id);
            active_ancestors.insert(item_id);
            stack.push(HeadTreeFrame {
                tree_id: item_id,
                prefix: child_path,
                items: loaded_sub.tree.tree_items,
                next_idx: 0,
                charged_bytes: frame_bytes,
            });
        }
    }

    Ok((trees, trees_frame_bytes))
}

/// Iteratively collect all tree OIDs reachable from `HEAD`'s commit tree
/// (bounded by depth, entry count, shared memory budget, and active-ancestor
/// cycle checks). Used by `--indexed-objects` so uncommitted Operation Log v2
/// snapshot trees written to `.libra/objects` by `libra add` are not mistaken
/// for valid cache-tree entries.
async fn head_tree_closure(
    storage: &ClientStorage,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(HashSet<ObjectHash>, usize)> {
    let head_oid = Head::current_commit_result().await.map_err(|source| {
        CliError::fatal(format!("failed to resolve HEAD: {source}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;
    let Some(head_oid) = head_oid else {
        return Ok((HashSet::new(), 0));
    };
    collect_head_tree_closure_with_budget(storage, head_oid, budget)
}

/// Stage index blob entries (stages 0..=3, skipping gitlinks) into
/// `pending_objects` or `uninteresting_objects` while charging every entry and
/// retained path against `budget` BEFORE allocating cloned path strings.
pub(super) fn stage_index_entries_with_budget(
    index: &Index,
    negated: bool,
    pending_objects: &mut Vec<PendingObject>,
    uninteresting_objects: &mut Vec<UninterestingObject>,
    budget: &mut ObjectWalkBudget,
    pending_frame_bytes: &mut usize,
) -> CliResult<()> {
    let mut borrowed_entries: Vec<(&str, u8, ObjectHash)> = Vec::new();
    let mut borrowed_frame_bytes = 0usize;
    let slot_bytes = std::mem::size_of::<(&str, u8, ObjectHash)>();

    for stage in 0u8..=3 {
        for entry in index.tracked_entries(stage) {
            if (entry.mode & 0o170000) == 0o160000 {
                continue;
            }
            budget.charge_entry(INDEXED_OBJECTS_CONTEXT)?;
            budget.charge_frame(slot_bytes, INDEXED_OBJECTS_CONTEXT)?;
            borrowed_frame_bytes = borrowed_frame_bytes.saturating_add(slot_bytes);
            borrowed_entries.push((entry.name.as_str(), entry.flags.stage, entry.hash));
        }
    }

    borrowed_entries.sort_by(|a, b| {
        a.0.as_bytes()
            .cmp(b.0.as_bytes())
            .then_with(|| a.1.cmp(&b.1))
    });

    for (name, _stage, oid) in borrowed_entries {
        if negated {
            let bytes = uninteresting_object_memory_bytes();
            budget.charge_frame(bytes, INDEXED_OBJECTS_CONTEXT)?;
            *pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
            uninteresting_objects.push(UninterestingObject {
                oid,
                kind: PendingObjectKind::Blob,
            });
        } else {
            let bytes = pending_object_memory_bytes(name.len());
            budget.charge_frame(bytes, INDEXED_OBJECTS_CONTEXT)?;
            *pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
            pending_objects.push(PendingObject {
                oid,
                kind: PendingObjectKind::Blob,
                name: name.to_owned(),
                user_provided: true,
            });
        }
    }

    budget.release_frame(borrowed_frame_bytes);
    Ok(())
}

/// Zero-allocation preflight check estimating the ancestor-directory footprint
/// of `compute_tree_ids_from_index` against `budget.remaining_live_bytes()`.
fn preflight_index_tree_build_budget(index: &Index, budget: &ObjectWalkBudget) -> CliResult<()> {
    let remaining = budget.remaining_live_bytes();
    let mut estimated_bytes = 0usize;
    for stage in 0u8..=3 {
        for entry in index.tracked_entries(stage) {
            let depth = entry.name.bytes().filter(|&b| b == b'/').count();
            if depth > MAX_OBJECT_WALK_DEPTH {
                return Err(CliError::fatal(format!(
                    "index path '{}' exceeds maximum tree depth ({MAX_OBJECT_WALK_DEPTH})",
                    entry.name
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
            }
            let entry_estimate = std::mem::size_of::<TreeItem>()
                .saturating_add(entry.name.len())
                .saturating_add(depth.saturating_mul(std::mem::size_of::<std::path::PathBuf>()));
            estimated_bytes = estimated_bytes.saturating_add(entry_estimate);
            if estimated_bytes > remaining {
                return Err(budget.memory_limit_error(INDEXED_OBJECTS_CONTEXT));
            }
        }
    }
    Ok(())
}

/// Queue index blobs (stages 0..=3, incl. intent-to-add, skipping gitlinks) and
/// existing clean index subtrees computed read-only via `compute_tree_ids_from_index`
/// (ADR-RL-07 / RL-10), charging every staged entry and HEAD tree read against
/// the shared `budget`.
async fn queue_indexed_objects(
    storage: &ClientStorage,
    negated: bool,
    pending_objects: &mut Vec<PendingObject>,
    uninteresting_objects: &mut Vec<UninterestingObject>,
    budget: &mut ObjectWalkBudget,
    pending_frame_bytes: &mut usize,
) -> CliResult<()> {
    let index_path = path::index();
    let mut index_file_frame_bytes = 0usize;
    let index = match std::fs::metadata(&index_path) {
        Ok(meta) => {
            let index_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
            budget.charge_frame(index_len, INDEXED_OBJECTS_CONTEXT)?;
            index_file_frame_bytes = index_len;
            Index::load_with_hash_kind(git_internal::hash::get_hash_kind(), &index_path).map_err(
                |error| {
                    budget.release_frame(index_file_frame_bytes);
                    CliError::fatal(format!("failed to read index: {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                        .with_exit_code(128)
                },
            )?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Index::new(),
        Err(error) => {
            return Err(CliError::fatal(format!("failed to stat index: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128));
        }
    };

    // 1. All index entries across stages 0..=3 in Git index order `(path, stage)`,
    //    including conflict stages and intent-to-add entries, skipping gitlinks.
    let result: CliResult<()> = async {
        stage_index_entries_with_budget(
            &index,
            negated,
            pending_objects,
            uninteresting_objects,
            budget,
            pending_frame_bytes,
        )?;

        // 2. Clean subtrees computed read-only from stage-0 non-intent-to-add entries
        //    that already exist in the local object database and belong to `HEAD`'s
        //    tree closure (approximating Git's valid cache-tree entries without
        //    writing any objects or picking up uncommitted Operation Log v2 index
        //    snapshot trees written by `libra add`).
        preflight_index_tree_build_budget(&index, budget)?;
        let computed_trees = crate::internal::tree_plumbing::compute_tree_ids_from_index(&index)
            .map_err(|error| {
                CliError::fatal(format!("failed to compute index tree ids: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
            })?;
        let (head_trees, head_trees_frame_bytes) = head_tree_closure(storage, budget).await?;
        let clean_trees: Vec<_> = computed_trees
            .into_iter()
            .filter(|tree| !tree.has_unclean_descendant && head_trees.contains(&tree.id))
            .collect();
        drop(head_trees);
        budget.release_frame(head_trees_frame_bytes);
        if clean_trees.is_empty() {
            return Ok(());
        }
        let clean_ids: Vec<ObjectHash> = clean_trees.iter().map(|tree| tree.id).collect();
        let existence = storage.exist_checked_many(&clean_ids).map_err(|error| {
            CliError::fatal(format!("failed to probe index tree objects: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
        for tree in clean_trees {
            if existence.get(&tree.id).copied().unwrap_or(false) {
                if negated {
                    let bytes = uninteresting_object_memory_bytes();
                    budget.charge_frame(bytes, INDEXED_OBJECTS_CONTEXT)?;
                    *pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                    uninteresting_objects.push(UninterestingObject {
                        oid: tree.id,
                        kind: PendingObjectKind::Tree,
                    });
                } else {
                    let bytes = pending_object_memory_bytes(tree.path.len());
                    budget.charge_frame(bytes, INDEXED_OBJECTS_CONTEXT)?;
                    *pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                    pending_objects.push(PendingObject {
                        oid: tree.id,
                        kind: PendingObjectKind::Tree,
                        name: tree.path,
                        user_provided: true,
                    });
                }
            }
        }
        Ok(())
    }
    .await;

    drop(index);
    budget.release_frame(index_file_frame_bytes);
    result
}

struct QueuedCommit {
    timestamp: usize,
    ordinal: u64,
    commit: Commit,
    charged_bytes: usize,
}

impl PartialEq for QueuedCommit {
    fn eq(&self, other: &Self) -> bool {
        self.timestamp == other.timestamp && self.ordinal == other.ordinal
    }
}

impl Eq for QueuedCommit {}

impl PartialOrd for QueuedCommit {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedCommit {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.timestamp
            .cmp(&other.timestamp)
            .then_with(|| other.ordinal.cmp(&self.ordinal))
    }
}

pub(super) fn load_shallow_set() -> CliResult<ShallowSet> {
    ShallowSet::load().map_err(|error| {
        CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
            .with_hint(error.hint())
    })
}

/// Load a commit for `rev-list` history walks with a strict per-commit and
/// remaining-budget byte cap, preserving `refs/replace` original commit IDs.
fn load_history_commit_bounded<S: ObjectWalkSource>(
    source: &S,
    commit_id: &ObjectHash,
    budget: &mut ObjectWalkBudget,
    context: &str,
) -> CliResult<Commit> {
    let limit = budget.commit_read_limit(context)?;
    let loaded = source
        .load_commit_local(commit_id, limit)
        .map_err(|error| {
            if is_missing_object_error(&error) {
                CliError::fatal(format!("storage broken, object not found: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
                    .with_hint("run 'libra fsck' to inspect missing history")
            } else {
                object_load_cli_error("commit", commit_id, None, error)
            }
        })?;
    budget.charge_decoded(loaded.raw_bytes, context)?;
    let mut commit = loaded.commit;
    if commit.id != *commit_id {
        commit.id = *commit_id;
    }
    Ok(commit)
}

/// Bounded date-priority commit history walk (BRL-03 / BRL-04) enforcing
/// per-commit read bounds and cumulative byte accounting against `budget`.
pub(super) fn walk_date_priority_with_budget<S: ObjectWalkSource>(
    source: &S,
    tip: ObjectHash,
    first_parent: bool,
    max_yield: Option<usize>,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<Vec<Commit>> {
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut seen_frame_bytes = 0usize;
    let mut queue: BinaryHeap<QueuedCommit> = BinaryHeap::new();
    let mut queue_frame_bytes = 0usize;
    let mut ordinal = 0u64;

    let enqueue = |commit_id: ObjectHash,
                   seen: &mut HashSet<ObjectHash>,
                   seen_frame_bytes: &mut usize,
                   queue: &mut BinaryHeap<QueuedCommit>,
                   queue_frame_bytes: &mut usize,
                   ordinal: &mut u64,
                   budget: &mut ObjectWalkBudget|
     -> CliResult<()> {
        if seen.contains(&commit_id) {
            return Ok(());
        }
        budget.charge_frame(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
        *seen_frame_bytes = seen_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
        seen.insert(commit_id);

        let commit =
            load_history_commit_bounded(source, &commit_id, budget, REV_LIST_COMMIT_CONTEXT)?;
        note_rev_list_commit_loaded();
        let entry_bytes = commit_memory_bytes(&commit).saturating_add(
            std::mem::size_of::<QueuedCommit>().saturating_sub(std::mem::size_of::<Commit>()),
        );
        budget.charge_frame(entry_bytes, REV_LIST_COMMIT_CONTEXT)?;
        *queue_frame_bytes = queue_frame_bytes.saturating_add(entry_bytes);

        let timestamp = commit.committer.timestamp;
        let discovered = *ordinal;
        *ordinal = ordinal.saturating_add(1);
        queue.push(QueuedCommit {
            timestamp,
            ordinal: discovered,
            commit,
            charged_bytes: entry_bytes,
        });
        Ok(())
    };

    enqueue(
        tip,
        &mut seen,
        &mut seen_frame_bytes,
        &mut queue,
        &mut queue_frame_bytes,
        &mut ordinal,
        budget,
    )?;

    let mut yielded = Vec::new();
    while max_yield.is_none_or(|limit| yielded.len() < limit) {
        let Some(item) = queue.pop() else {
            break;
        };
        let parent_ids: Vec<ObjectHash> = {
            let parents = shallow.parents_for_walk(&item.commit.id, &item.commit.parent_commit_ids);
            let parents = if first_parent {
                parents.get(..1).unwrap_or(&[])
            } else {
                parents
            };
            parents.to_vec()
        };
        for parent in parent_ids {
            enqueue(
                parent,
                &mut seen,
                &mut seen_frame_bytes,
                &mut queue,
                &mut queue_frame_bytes,
                &mut ordinal,
                budget,
            )?;
        }
        queue_frame_bytes = queue_frame_bytes.saturating_sub(item.charged_bytes);
        budget.release_frame(item.charged_bytes);
        let retained = commit_memory_bytes(&item.commit);
        budget.charge_retained(retained, REV_LIST_COMMIT_CONTEXT)?;
        yielded.push(item.commit);
    }

    drop(queue);
    budget.release_frame(queue_frame_bytes);
    drop(seen);
    budget.release_frame(seen_frame_bytes);
    Ok(yielded)
}

/// Collect reachable commits via the bounded date-priority walker (BRL-03 / BRL-04).
///
/// When `max_count` is set, the walk stops after yielding `skip + max_count`
/// commits (parents of those yields are still enqueued). Unlimited walks run to
/// completion so limited output stays a prefix of unlimited output.
/// Non-commit tips (tree/blob/tag-to-tree) yield zero commits without `--objects`.
pub(super) async fn collect_date_priority_selection(
    tip_spec: &str,
    first_parent: bool,
    skip: usize,
    max_count: Option<usize>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<RevListSelection> {
    let storage = ClientStorage::try_init(path::objects())?;
    let endpoint = resolve_object_endpoint(tip_spec, &storage, budget).await?;
    budget.release_frame(endpoint.tags_frame_bytes);
    let ResolvedTarget::Commit(tip) = endpoint.target else {
        return Ok(RevListSelection {
            input: tip_spec.to_string(),
            inputs: vec![tip_spec.to_string()],
            commits: Vec::new(),
            sides: HashMap::new(),
            excluded: HashSet::new(),
            bottoms: HashSet::new(),
            pending_objects: Vec::new(),
            uninteresting_objects: Vec::new(),
            provided_commits: HashSet::new(),
            pending_frame_bytes: 0,
        });
    };
    let shallow = load_shallow_set()?;
    let max_yield = max_count.map(|n| skip.saturating_add(n));
    let commits =
        walk_date_priority_with_budget(&storage, tip, first_parent, max_yield, &shallow, budget)?;
    let mut provided_commits = HashSet::new();
    provided_commits.insert(tip);
    Ok(RevListSelection {
        input: tip_spec.to_string(),
        inputs: vec![tip_spec.to_string()],
        commits,
        sides: HashMap::new(),
        excluded: HashSet::new(),
        bottoms: HashSet::new(),
        pending_objects: Vec::new(),
        uninteresting_objects: Vec::new(),
        provided_commits,
        pending_frame_bytes: 0,
    })
}

pub(super) async fn resolve_revision_selection(
    evaluated: &[EvaluatedRevInput],
    display_inputs: Vec<String>,
    first_parent: bool,
    no_walk: bool,
    budget: &mut ObjectWalkBudget,
) -> CliResult<RevListSelection> {
    let storage = ClientStorage::try_init(path::objects())?;
    let shallow = load_shallow_set()?;
    let mut included = Vec::<Commit>::new();
    let mut included_ids = HashSet::<String>::new();
    let mut excluded = HashSet::<String>::new();
    let mut bottoms = HashSet::<String>::new();
    let mut sides = HashMap::<String, RevListSide>::new();
    let mut pending_objects = Vec::<PendingObject>::new();
    let mut uninteresting_objects = Vec::<UninterestingObject>::new();
    let mut provided_commits = HashSet::<ObjectHash>::new();
    let mut pending_frame_bytes = 0usize;

    for input in evaluated {
        match input {
            EvaluatedRevInput::Single {
                spec,
                negated: false,
            } => {
                let endpoint = resolve_object_endpoint(spec, &storage, budget).await?;
                budget.release_frame(endpoint.tags_frame_bytes);
                for (tag_oid, tag_name) in endpoint.tags {
                    let bytes = pending_object_memory_bytes(tag_name.len());
                    budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                    pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                    pending_objects.push(PendingObject {
                        oid: tag_oid,
                        kind: PendingObjectKind::Tag,
                        name: tag_name,
                        user_provided: true,
                    });
                }
                match endpoint.target {
                    ResolvedTarget::Commit(commit_id) => {
                        if provided_commits.insert(commit_id) {
                            budget
                                .charge_retained(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
                        }
                        if no_walk {
                            include_tip_hash_with_budget(
                                &storage,
                                commit_id,
                                &mut included,
                                &mut included_ids,
                                budget,
                            )?;
                        } else {
                            let (reachable, frame_bytes) = collect_reachable_commits_with_budget(
                                &storage,
                                commit_id,
                                first_parent,
                                &shallow,
                                budget,
                            )?;
                            budget.release_frame(frame_bytes);
                            insert_commits_with_budget(
                                reachable,
                                &mut included,
                                &mut included_ids,
                                budget,
                            )?;
                        }
                    }
                    ResolvedTarget::Tree(tree_id, name) => {
                        let bytes = pending_object_memory_bytes(name.len());
                        budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                        pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                        pending_objects.push(PendingObject {
                            oid: tree_id,
                            kind: PendingObjectKind::Tree,
                            name,
                            user_provided: true,
                        });
                    }
                    ResolvedTarget::Blob(blob_id, name) => {
                        let bytes = pending_object_memory_bytes(name.len());
                        budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                        pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                        pending_objects.push(PendingObject {
                            oid: blob_id,
                            kind: PendingObjectKind::Blob,
                            name,
                            user_provided: true,
                        });
                    }
                }
            }
            EvaluatedRevInput::Single {
                spec,
                negated: true,
            } => {
                let endpoint = resolve_object_endpoint(spec, &storage, budget).await?;
                budget.release_frame(endpoint.tags_frame_bytes);
                for (tag_oid, _tag_name) in endpoint.tags {
                    let bytes = uninteresting_object_memory_bytes();
                    budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                    pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                    uninteresting_objects.push(UninterestingObject {
                        oid: tag_oid,
                        kind: PendingObjectKind::Tag,
                    });
                }
                match endpoint.target {
                    ResolvedTarget::Commit(commit_id) => {
                        let commit_str = commit_id.to_string();
                        if bottoms.insert(commit_str.clone()) {
                            budget.charge_retained(
                                string_set_entry_bytes(commit_str.len()),
                                REV_LIST_COMMIT_CONTEXT,
                            )?;
                        }
                        if no_walk {
                            if excluded.insert(commit_str.clone()) {
                                budget.charge_retained(
                                    string_set_entry_bytes(commit_str.len()),
                                    REV_LIST_COMMIT_CONTEXT,
                                )?;
                            }
                        } else {
                            collect_excluded_commit_ids_with_budget(
                                &storage,
                                commit_id,
                                first_parent,
                                &shallow,
                                &mut excluded,
                                budget,
                            )?;
                        }
                    }
                    ResolvedTarget::Tree(tree_id, _name) => {
                        let bytes = uninteresting_object_memory_bytes();
                        budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                        pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                        uninteresting_objects.push(UninterestingObject {
                            oid: tree_id,
                            kind: PendingObjectKind::Tree,
                        });
                    }
                    ResolvedTarget::Blob(blob_id, _name) => {
                        let bytes = uninteresting_object_memory_bytes();
                        budget.charge_frame(bytes, REV_LIST_COMMIT_CONTEXT)?;
                        pending_frame_bytes = pending_frame_bytes.saturating_add(bytes);
                        uninteresting_objects.push(UninterestingObject {
                            oid: blob_id,
                            kind: PendingObjectKind::Blob,
                        });
                    }
                }
            }
            EvaluatedRevInput::Symmetric {
                left,
                right,
                negated: false,
            } => {
                let left_id = resolve_commit(left, budget).await?;
                let right_id = resolve_commit(right, budget).await?;
                if provided_commits.insert(left_id) {
                    budget.charge_retained(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
                }
                if provided_commits.insert(right_id) {
                    budget.charge_retained(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
                }
                let (left_commits, left_frame_bytes) = collect_reachable_commits_with_budget(
                    &storage,
                    left_id,
                    first_parent,
                    &shallow,
                    budget,
                )?;
                let (right_commits, right_frame_bytes) = collect_reachable_commits_with_budget(
                    &storage,
                    right_id,
                    first_parent,
                    &shallow,
                    budget,
                )?;
                let left_ids = commit_id_set(&left_commits);
                let right_ids = commit_id_set(&right_commits);
                let common_ids = left_ids
                    .intersection(&right_ids)
                    .cloned()
                    .collect::<HashSet<_>>();
                for id in &common_ids {
                    if excluded.insert(id.clone()) {
                        budget.charge_retained(
                            string_set_entry_bytes(id.len()),
                            REV_LIST_COMMIT_CONTEXT,
                        )?;
                    }
                }
                record_symmetric_bottoms(
                    &left_commits,
                    &right_commits,
                    &common_ids,
                    &mut bottoms,
                    budget,
                )?;
                budget.release_frame(left_frame_bytes);
                insert_commits_with_side_budget(
                    left_commits,
                    RevListSide::Left,
                    &common_ids,
                    &mut included,
                    &mut included_ids,
                    &mut sides,
                    budget,
                )?;
                budget.release_frame(right_frame_bytes);
                insert_commits_with_side_budget(
                    right_commits,
                    RevListSide::Right,
                    &common_ids,
                    &mut included,
                    &mut included_ids,
                    &mut sides,
                    budget,
                )?;
            }
            EvaluatedRevInput::Symmetric {
                left,
                right,
                negated: true,
            } => {
                let left_id = resolve_commit(left, budget).await?;
                let right_id = resolve_commit(right, budget).await?;
                let left_str = left_id.to_string();
                let right_str = right_id.to_string();
                if bottoms.insert(left_str.clone()) {
                    budget.charge_retained(
                        string_set_entry_bytes(left_str.len()),
                        REV_LIST_COMMIT_CONTEXT,
                    )?;
                }
                if bottoms.insert(right_str.clone()) {
                    budget.charge_retained(
                        string_set_entry_bytes(right_str.len()),
                        REV_LIST_COMMIT_CONTEXT,
                    )?;
                }
                let (left_commits, left_frame_bytes) = collect_reachable_commits_with_budget(
                    &storage,
                    left_id,
                    first_parent,
                    &shallow,
                    budget,
                )?;
                let (right_commits, right_frame_bytes) = collect_reachable_commits_with_budget(
                    &storage,
                    right_id,
                    first_parent,
                    &shallow,
                    budget,
                )?;
                let left_ids = commit_id_set(&left_commits);
                let right_ids = commit_id_set(&right_commits);
                let common_ids = left_ids
                    .intersection(&right_ids)
                    .cloned()
                    .collect::<HashSet<_>>();
                drop(right_commits);
                budget.release_frame(right_frame_bytes);
                if no_walk {
                    if excluded.insert(left_str.clone()) {
                        budget.charge_retained(
                            string_set_entry_bytes(left_str.len()),
                            REV_LIST_COMMIT_CONTEXT,
                        )?;
                    }
                    if excluded.insert(right_str.clone()) {
                        budget.charge_retained(
                            string_set_entry_bytes(right_str.len()),
                            REV_LIST_COMMIT_CONTEXT,
                        )?;
                    }
                } else {
                    for id in left_ids.iter().chain(right_ids.iter()) {
                        if excluded.insert(id.clone()) {
                            budget.charge_retained(
                                string_set_entry_bytes(id.len()),
                                REV_LIST_COMMIT_CONTEXT,
                            )?;
                        }
                    }
                }
                budget.release_frame(left_frame_bytes);
                for commit in left_commits {
                    let id = commit.id.to_string();
                    if common_ids.contains(&id) && included_ids.insert(id.clone()) {
                        let bytes = commit_memory_bytes(&commit)
                            .saturating_add(string_set_entry_bytes(id.len()));
                        budget.charge_retained(bytes, REV_LIST_COMMIT_CONTEXT)?;
                        included.push(commit);
                    }
                }
            }
            EvaluatedRevInput::IndexedObjects { negated } => {
                queue_indexed_objects(
                    &storage,
                    *negated,
                    &mut pending_objects,
                    &mut uninteresting_objects,
                    budget,
                    &mut pending_frame_bytes,
                )
                .await?;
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
        pending_objects,
        uninteresting_objects,
        provided_commits,
        pending_frame_bytes,
    })
}

fn record_symmetric_bottoms(
    left_commits: &[Commit],
    right_commits: &[Commit],
    common_ids: &HashSet<String>,
    bottoms: &mut HashSet<String>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let mut insert_bottom = |id: String| -> CliResult<()> {
        if bottoms.insert(id.clone()) {
            budget.charge_retained(string_set_entry_bytes(id.len()), REV_LIST_COMMIT_CONTEXT)?;
        }
        Ok(())
    };
    if let Some(first) = left_commits.first() {
        let id = first.id.to_string();
        if common_ids.contains(&id) {
            insert_bottom(id)?;
        }
    }
    if let Some(first) = right_commits.first() {
        let id = first.id.to_string();
        if common_ids.contains(&id) {
            insert_bottom(id)?;
        }
    }
    for commit in left_commits.iter().chain(right_commits.iter()) {
        if !common_ids.contains(&commit.id.to_string()) {
            for parent in &commit.parent_commit_ids {
                // SHALLOW-DISPLAY: boundary check against already-walked common_ids
                let pid = parent.to_string();
                if common_ids.contains(&pid) {
                    insert_bottom(pid)?;
                }
            }
        }
    }
    Ok(())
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

/// `--no-walk`: load only the tip commit itself under `budget`, never its
/// ancestors.
pub(super) fn include_tip_hash_with_budget<S: ObjectWalkSource>(
    source: &S,
    hash: ObjectHash,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let id = hash.to_string();
    if included_ids.contains(&id) {
        return Ok(());
    }
    let commit = load_history_commit_bounded(source, &hash, budget, REV_LIST_COMMIT_CONTEXT)?;
    let bytes = commit_memory_bytes(&commit).saturating_add(string_set_entry_bytes(id.len()));
    budget.charge_retained(bytes, REV_LIST_COMMIT_CONTEXT)?;
    included_ids.insert(id);
    included.push(commit);
    Ok(())
}

/// Bounded reachable-commit traversal (BFS or first-parent chain) enforcing
/// per-commit byte caps and cumulative `budget` accounting. Returns
/// `(commits, commits_frame_bytes)` so the caller can transfer retained commit
/// charges cleanly.
pub(super) fn collect_reachable_commits_with_budget<S: ObjectWalkSource>(
    source: &S,
    start: ObjectHash,
    first_parent: bool,
    shallow: &ShallowSet,
    budget: &mut ObjectWalkBudget,
) -> CliResult<(Vec<Commit>, usize)> {
    let mut commits = Vec::new();
    let mut commits_frame_bytes = 0usize;
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut seen_frame_bytes = 0usize;

    if first_parent {
        let mut current = Some(start);
        while let Some(commit_id) = current {
            if seen.contains(&commit_id) {
                break;
            }
            budget.charge_frame(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
            seen_frame_bytes = seen_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
            seen.insert(commit_id);

            let commit =
                load_history_commit_bounded(source, &commit_id, budget, REV_LIST_COMMIT_CONTEXT)?;
            let commit_bytes = commit_memory_bytes(&commit);
            budget.charge_frame(commit_bytes, REV_LIST_COMMIT_CONTEXT)?;
            commits_frame_bytes = commits_frame_bytes.saturating_add(commit_bytes);
            current = shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                .first()
                .copied();
            commits.push(commit);
        }
    } else {
        let mut queue: VecDeque<ObjectHash> = VecDeque::new();
        let mut queue_frame_bytes = 0usize;
        let q_entry = std::mem::size_of::<ObjectHash>();
        budget.charge_frame(q_entry, REV_LIST_COMMIT_CONTEXT)?;
        queue_frame_bytes = queue_frame_bytes.saturating_add(q_entry);
        queue.push_back(start);

        while let Some(commit_id) = queue.pop_front() {
            queue_frame_bytes = queue_frame_bytes.saturating_sub(q_entry);
            budget.release_frame(q_entry);
            if seen.contains(&commit_id) {
                continue;
            }
            budget.charge_frame(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
            seen_frame_bytes = seen_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
            seen.insert(commit_id);

            let commit =
                load_history_commit_bounded(source, &commit_id, budget, REV_LIST_COMMIT_CONTEXT)?;
            let commit_bytes = commit_memory_bytes(&commit);
            budget.charge_frame(commit_bytes, REV_LIST_COMMIT_CONTEXT)?;
            commits_frame_bytes = commits_frame_bytes.saturating_add(commit_bytes);
            for parent_commit_id in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids)
            {
                if !seen.contains(parent_commit_id) {
                    budget.charge_frame(q_entry, REV_LIST_COMMIT_CONTEXT)?;
                    queue_frame_bytes = queue_frame_bytes.saturating_add(q_entry);
                    queue.push_back(*parent_commit_id);
                }
            }
            commits.push(commit);
        }
        drop(queue);
        budget.release_frame(queue_frame_bytes);
    }

    drop(seen);
    budget.release_frame(seen_frame_bytes);
    Ok((commits, commits_frame_bytes))
}

/// Bounded excluded-commit closure traversal that drops each loaded `Commit`
/// immediately after queueing its parents, retaining only OID strings in
/// `excluded` charged against `budget`.
fn collect_excluded_commit_ids_with_budget<S: ObjectWalkSource>(
    source: &S,
    start: ObjectHash,
    first_parent: bool,
    shallow: &ShallowSet,
    excluded: &mut HashSet<String>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut seen_frame_bytes = 0usize;
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut queue_frame_bytes = 0usize;
    let q_entry = std::mem::size_of::<ObjectHash>();

    budget.charge_frame(q_entry, REV_LIST_COMMIT_CONTEXT)?;
    queue_frame_bytes = queue_frame_bytes.saturating_add(q_entry);
    queue.push_back(start);

    while let Some(commit_id) = queue.pop_front() {
        queue_frame_bytes = queue_frame_bytes.saturating_sub(q_entry);
        budget.release_frame(q_entry);
        if seen.contains(&commit_id) {
            continue;
        }
        budget.charge_frame(HASH_SET_ENTRY_BYTES, REV_LIST_COMMIT_CONTEXT)?;
        seen_frame_bytes = seen_frame_bytes.saturating_add(HASH_SET_ENTRY_BYTES);
        seen.insert(commit_id);

        let commit =
            load_history_commit_bounded(source, &commit_id, budget, REV_LIST_COMMIT_CONTEXT)?;
        let id = commit.id.to_string();
        if excluded.insert(id.clone()) {
            budget.charge_retained(string_set_entry_bytes(id.len()), REV_LIST_COMMIT_CONTEXT)?;
        }
        let parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
        let parents = if first_parent {
            parents.get(..1).unwrap_or(&[])
        } else {
            parents
        };
        for parent_commit_id in parents {
            if !seen.contains(parent_commit_id) {
                budget.charge_frame(q_entry, REV_LIST_COMMIT_CONTEXT)?;
                queue_frame_bytes = queue_frame_bytes.saturating_add(q_entry);
                queue.push_back(*parent_commit_id);
            }
        }
    }

    drop(queue);
    budget.release_frame(queue_frame_bytes);
    drop(seen);
    budget.release_frame(seen_frame_bytes);
    Ok(())
}

async fn resolve_commit(spec: &str, budget: &mut ObjectWalkBudget) -> CliResult<ObjectHash> {
    let (tag_limit, commit_limit, tree_limit, remaining) =
        budget.spec_read_limits(REV_LIST_COMMIT_CONTEXT)?;
    let (commit_id, decoded_bytes) = util::get_commit_base_bounded_with_limits_typed(
        spec,
        tag_limit,
        commit_limit,
        tree_limit,
        remaining,
    )
    .await
    .map_err(|err| rev_list_target_error(spec, err))?;
    budget.charge_decoded(decoded_bytes, REV_LIST_COMMIT_CONTEXT)?;
    Ok(commit_id)
}

fn insert_commits_with_budget(
    commits: Vec<Commit>,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    for commit in commits {
        let id = commit.id.to_string();
        if included_ids.insert(id.clone()) {
            let bytes =
                commit_memory_bytes(&commit).saturating_add(string_set_entry_bytes(id.len()));
            budget.charge_retained(bytes, REV_LIST_COMMIT_CONTEXT)?;
            included.push(commit);
        }
    }
    Ok(())
}

fn insert_commits_with_side_budget(
    commits: Vec<Commit>,
    side: RevListSide,
    common_ids: &HashSet<String>,
    included: &mut Vec<Commit>,
    included_ids: &mut HashSet<String>,
    sides: &mut HashMap<String, RevListSide>,
    budget: &mut ObjectWalkBudget,
) -> CliResult<()> {
    for commit in commits {
        let id = commit.id.to_string();
        if !common_ids.contains(&id) && !sides.contains_key(&id) {
            budget.charge_retained(
                string_set_entry_bytes(id.len()).saturating_add(std::mem::size_of::<RevListSide>()),
                REV_LIST_COMMIT_CONTEXT,
            )?;
            sides.insert(id.clone(), side);
        }
        if included_ids.insert(id.clone()) {
            let bytes =
                commit_memory_bytes(&commit).saturating_add(string_set_entry_bytes(id.len()));
            budget.charge_retained(bytes, REV_LIST_COMMIT_CONTEXT)?;
            included.push(commit);
        }
    }
    Ok(())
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
