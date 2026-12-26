//! Switch command to change branches safely, validating clean state, handling creation, and delegating checkout behavior to restore logic.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{index::Index, object::tree::TreeItemMode},
};
use serde::Serialize;

use super::{
    branch, checkout,
    restore::{self},
    status,
};
use crate::{
    command::{load_object, status::StatusArgs},
    internal::{
        ai::automation::{VCS_EVENT_POST_SWITCH, dispatch_current_repo_vcs_event_to_history},
        branch::{self as repo_branch, Branch},
        config::ConfigKv,
        db::get_db_conn_instance,
        head::Head,
        reflog::{Reflog, ReflogAction, ReflogContext, with_reflog},
        repo_hooks::{RepoHook, run_advisory_repo_hook},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        object_ext::TreeExt,
        output::{OutputConfig, emit_json_data},
        path, path_case,
        text::levenshtein,
        util,
        util::get_commit_base,
        worktree,
    },
};

fn is_internal_switch_target(name: &str) -> bool {
    repo_branch::is_ai_managed_branch(name)
}

const SWITCH_EXAMPLES: &str = "\
EXAMPLES:
    libra switch main                      Switch to an existing branch
    libra switch -                         Return to the previous checkout target
    libra switch -c feature-x              Create and switch to a new branch
    libra switch -c fix-123 abc1234        Create branch from specific commit
    libra switch --detach                  Detach HEAD at the current commit
    libra switch --detach v1.0             Detach HEAD at a tag
    libra switch --track origin/main       Track and switch to remote branch
    libra switch feature                   Auto-create a tracking branch from a unique remote (guess)
    libra switch --no-guess feature        Disable remote-tracking guessing
    libra switch --json main               Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = SWITCH_EXAMPLES)]
pub struct SwitchArgs {
    /// Target branch, commit, or remote-tracking ref; use `-` for the previous checkout target
    pub branch: Option<String>,

    /// Create a new branch based on the given branch or current HEAD, and switch to it
    #[clap(long, short, group = "sub")]
    pub create: Option<String>,

    /// Create a new branch even if it already exists, and switch to it
    #[clap(long, short = 'C', group = "sub")]
    pub force_create: Option<String>,

    /// Create a new unborn orphan branch with no parents, clearing the index and tracked worktree files
    #[clap(long, group = "sub")]
    pub orphan: Option<String>,

    /// Switch to a commit
    #[clap(long, short, action, default_value = "false", group = "sub")]
    pub detach: bool,

    #[clap(
        short = 't',
        long = "track",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "direct",
        value_name = "MODE",
        value_parser = branch::parse_track_mode,
        overrides_with = "no_track",
        conflicts_with = "detach",
        help = "Set upstream tracking when switching or creating a branch (direct or inherit)"
    )]
    pub track: Option<branch::BranchTrackMode>,

    /// Do not set up upstream tracking configuration even when creating from a
    /// remote-tracking branch or with `branch.autoSetupMerge` configured.
    #[clap(long = "no-track", overrides_with = "track", conflicts_with = "detach")]
    pub no_track: bool,

    /// Proceed even with local changes, discarding them when switching to a
    /// different commit (untracked files that would be overwritten are still
    /// guarded).
    #[clap(short = 'f', long = "force", visible_alias = "discard-changes")]
    pub force: bool,

    /// Switch to a branch even if it is already checked out in another worktree.
    /// Accepted for Git parity, but NOT honored against a real collision: each
    /// worktree owns its HEAD, and one branch may be checked out by at most one
    /// live worktree (ADR-0714-09), so switching to a branch held by another
    /// worktree is refused with or without this flag. It is a silent no-op in a
    /// single-worktree repository.
    #[clap(long = "ignore-other-worktrees")]
    pub ignore_other_worktrees: bool,

    #[cfg_attr(
        doc,
        doc = " When `<branch>` is not a local branch but matches exactly one"
    )]
    #[cfg_attr(
        not(doc),
        doc = " When <branch> is not a local branch but matches exactly one"
    )]
    /// remote-tracking branch, create a local branch tracking it and switch
    /// (Git's DWIM). Enabled by default; overrides `checkout.guess`.
    #[clap(long, overrides_with = "no_guess")]
    pub guess: bool,

    /// Disable the remote-tracking guess; require an existing local branch or
    /// an explicit `--track <remote>/<branch>`. Overrides `checkout.guess`.
    #[clap(long = "no-guess", overrides_with = "guess")]
    pub no_guess: bool,

    /// Do not show a progress meter. Accepted for Git parity and is a no-op:
    /// Libra's switch never renders a progress meter, so there is nothing to
    /// suppress.
    #[clap(long = "no-progress")]
    pub no_progress: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchTrackingInfo {
    pub remote: String,
    pub remote_branch: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchOutput {
    pub previous_branch: Option<String>,
    pub previous_commit: Option<String>,
    pub branch: Option<String>,
    pub commit: String,
    pub created: bool,
    pub detached: bool,
    /// True when HEAD points at a branch whose ref does not exist yet.
    pub unborn: bool,
    /// True when the target branch equals the current branch (no-op switch).
    pub already_on: bool,
    pub tracking: Option<SwitchTrackingInfo>,
}

// ---------------------------------------------------------------------------
// Structured error types
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum SwitchError {
    #[error("{0}")]
    CaseCollision(crate::utils::error::CliError),

    /// lore.md 2.1: the target branch is already checked out in another worktree.
    #[error("{0}")]
    WorktreeConflict(crate::utils::error::CliError),

    #[error("remote branch name is required")]
    MissingTrackTarget,

    #[error("branch name is required when using --detach")]
    MissingDetachTarget,

    #[error("You are on a branch yet to be born")]
    UnbornHead,

    #[error("branch name is required")]
    MissingBranchName,

    #[error("branch '{name}' not found")]
    BranchNotFound { name: String, similar: Vec<String> },

    #[error("a branch is expected, got remote branch '{0}'")]
    GotRemoteBranch(String),

    #[error("remote branch '{remote}/{branch}' not found")]
    RemoteBranchNotFound { remote: String, branch: String },

    #[error("invalid remote branch '{0}'")]
    InvalidRemoteBranch(String),

    #[error("'{branch}' matched multiple remote-tracking branches")]
    AmbiguousGuessRemote {
        branch: String,
        remotes: Vec<String>,
    },

    #[error("a branch named '{0}' already exists")]
    BranchAlreadyExists(String),

    #[error("failed to delete existing branch '{branch}': {detail}")]
    BranchDelete { branch: String, detail: String },

    #[error("'{0}' is a reserved branch name")]
    InternalBranchBlocked(String),

    #[error("unstaged changes, can't switch branch")]
    DirtyUnstaged,

    #[error("uncommitted changes, can't switch branch")]
    DirtyUncommitted,

    #[error("untracked working tree file would be overwritten by switch: {0}")]
    UntrackedOverwrite(String),

    #[error("failed to determine working tree status: {0}")]
    StatusCheck(String),

    #[error("failed to resolve commit: {0}")]
    CommitResolve(String),

    #[error("failed to create branch '{branch}': {detail}")]
    BranchCreate { branch: String, detail: String },

    #[error("failed to update HEAD: {0}")]
    HeadUpdate(String),

    #[error(transparent)]
    DelegatedCli(#[from] CliError),
}

impl From<SwitchError> for CliError {
    fn from(error: SwitchError) -> Self {
        match error {
            SwitchError::CaseCollision(inner) => inner,
            SwitchError::WorktreeConflict(inner) => inner,
            SwitchError::MissingTrackTarget => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("provide a remote branch name, for example 'origin/main'."),
            SwitchError::MissingDetachTarget => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("provide a commit, tag, or branch to detach at."),
            SwitchError::UnbornHead => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            SwitchError::MissingBranchName => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("provide a branch name."),
            SwitchError::BranchNotFound {
                ref name,
                ref similar,
            } => {
                let mut err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint(format!("create it with 'libra switch -c {}'.", name));
                for s in similar {
                    err = err.with_hint(format!("did you mean '{}'?", s));
                }
                err
            }
            SwitchError::GotRemoteBranch(ref name) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(format!(
                    "use 'libra switch --track {}' to create a local tracking branch.",
                    name
                )),
            SwitchError::RemoteBranchNotFound { ref remote, .. } => {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint(format!(
                        "Run 'libra fetch {}' to update remote-tracking branches.",
                        remote
                    ))
            }
            SwitchError::InvalidRemoteBranch(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("expected format: 'remote/branch'."),
            SwitchError::AmbiguousGuessRemote {
                ref branch,
                ref remotes,
            } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint(format!("it exists on remotes: {}.", remotes.join(", ")))
                .with_hint(format!(
                    "use 'libra switch --track <remote>/{branch}' to pick one, or set checkout.defaultRemote."
                )),
            SwitchError::BranchAlreadyExists(ref name) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint(format!(
                    "use 'libra switch {}' if you meant the existing local branch, or 'libra switch -C {0}' to reset it.",
                    name
                )),
            // A branch another worktree holds is a conflict, not an I/O fault.
            SwitchError::BranchDelete { ref branch, ref detail } => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&error).unwrap_or_else(|| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                        .with_hint(format!(
                            "branch '{branch}' could not be deleted before force-create: {detail}"
                        ))
                })
            }
            SwitchError::InternalBranchBlocked(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget),
            SwitchError::DirtyUnstaged => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("commit or stash your changes before switching."),
            SwitchError::DirtyUncommitted => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("commit or stash your changes before switching."),
            SwitchError::UntrackedOverwrite(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("move or remove it before switching."),
            SwitchError::StatusCheck(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            SwitchError::CommitResolve(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("check the revision name and try again."),
            SwitchError::BranchCreate { .. } => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&error).unwrap_or_else(
                    || {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    },
                )
            }
            // §C.13: a HEAD/branch write refused because another worktree
            // has the branch checked out is a CONFLICT, not a write fault —
            // `switch -C` reaches the seam directly.
            SwitchError::HeadUpdate(..) => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&error).unwrap_or_else(
                    || {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    },
                )
            }
            SwitchError::DelegatedCli(cli_err) => cli_err,
        }
    }
}

fn map_branch_store_error(error: repo_branch::BranchStoreError) -> SwitchError {
    match error {
        repo_branch::BranchStoreError::AlreadyExists(name) => SwitchError::DelegatedCli(
            CliError::fatal(format!("branch '{name}' already exists"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        ),
        repo_branch::BranchStoreError::Query(detail) => SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read branch storage: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
        repo_branch::BranchStoreError::Corrupt { .. } => {
            repo_corrupt_switch_error(error.to_string())
        }
        repo_branch::BranchStoreError::NotFound(name) => SwitchError::DelegatedCli(
            CliError::fatal(format!("branch '{name}' not found"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        ),
        repo_branch::BranchStoreError::Delete { name, detail } => SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to delete branch '{name}': {detail}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
        // §C.13 LBR-CONFLICT-002. `switch -C` reaches the delete seam
        // directly, so this is the arm a real collision takes.
        repo_branch::BranchStoreError::CheckedOutElsewhere { .. } => SwitchError::DelegatedCli(
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint(
                    "the other worktree must switch away first; `libra worktree list` shows \
                     which one holds it",
                ),
        ),
    }
}

fn invalid_branch_name_error(branch_name: &str) -> CliError {
    CliError::fatal(format!("'{}' is not a valid branch name", branch_name))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

fn existing_branch_conflict_error(branch_name: &str) -> CliError {
    CliError::fatal(format!("a branch named '{}' already exists", branch_name))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
}

fn invalid_branch_base_error(target: &str) -> CliError {
    CliError::fatal(format!("not a valid object name: '{}'", target))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

async fn validate_new_branch_request(
    new_branch_name: &str,
    branch_or_commit: Option<&str>,
    allow_existing: bool,
) -> Result<(), SwitchError> {
    if !branch::is_valid_git_branch_name(new_branch_name) {
        return Err(SwitchError::DelegatedCli(invalid_branch_name_error(
            new_branch_name,
        )));
    }
    if repo_branch::is_ai_managed_branch(new_branch_name) {
        return Err(SwitchError::InternalBranchBlocked(
            new_branch_name.to_string(),
        ));
    }
    if !allow_existing
        && Branch::find_branch_result(new_branch_name, None)
            .await
            .map_err(map_branch_store_error)?
            .is_some()
    {
        return Err(SwitchError::DelegatedCli(existing_branch_conflict_error(
            new_branch_name,
        )));
    }
    if let Some(target) = branch_or_commit {
        get_commit_base(target)
            .await
            .map_err(|_| SwitchError::DelegatedCli(invalid_branch_base_error(target)))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ResolvedSwitchBranch {
    name: String,
    commit: ObjectHash,
}

#[derive(Debug, Clone)]
pub(crate) enum PreviousCheckoutTarget {
    Branch { name: String, commit: ObjectHash },
    Detached { commit: ObjectHash },
}

fn previous_checkout_source(message: &str) -> Option<(&str, &str)> {
    let movement = message.strip_prefix("moving from ")?;
    let (from, to) = movement.rsplit_once(" to ")?;
    if from.is_empty() || to.is_empty() {
        return None;
    }
    Some((from, to))
}

fn detached_source_matches_old_oid(source: &str, old_oid: &str) -> bool {
    source.len() >= 4
        && source.len() <= old_oid.len()
        && source.bytes().all(|byte| byte.is_ascii_hexdigit())
        && old_oid.starts_with(source)
}

fn previous_checkout_unavailable_error() -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal("no previous checkout target is available")
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("switch to another branch or commit first."),
    )
}

fn previous_checkout_read_error(detail: impl Into<String>) -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal(format!(
            "failed to read the current worktree HEAD reflog: {}",
            detail.into()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_hint("check .libra/libra.db permissions and retry."),
    )
}

fn previous_checkout_invalid_error(detail: impl Into<String>) -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal(format!(
            "the current worktree HEAD navigation record is invalid: {}",
            detail.into()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_hint(
            "inspect 'libra reflog show HEAD' and remove or repair the corrupt newest navigation entry.",
        ),
    )
}

/// Resolve `-` from the current worktree's HEAD reflog without changing any
/// repository state. Branch sources follow the branch's current tip; detached
/// sources use the full old OID stored in the reflog instead of its abbreviated
/// display value.
pub(crate) async fn resolve_previous_checkout_target() -> Result<PreviousCheckoutTarget, SwitchError>
{
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| previous_checkout_read_error(error.to_string()))?;
    let (entry, source_branch) = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| previous_checkout_read_error(error.to_string()))?;
            let entry = Reflog::find_latest_navigation_with_store(&*store)
                .await
                .map_err(|error| previous_checkout_read_error(error.to_string()))?
                .ok_or_else(previous_checkout_unavailable_error)?;
            let (source, _) = previous_checkout_source(&entry.message).ok_or_else(|| {
                previous_checkout_invalid_error(format!(
                    "{} entry {} has a malformed movement message",
                    entry.action, entry.id
                ))
            })?;
            let branch = Branch::find_branch_result_with_store(&*store, source, None)
                .await
                .map_err(map_branch_store_error)?;
            (entry, branch)
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let entry = Reflog::find_latest_navigation(&db)
                .await
                .map_err(|error| previous_checkout_read_error(error.to_string()))?
                .ok_or_else(previous_checkout_unavailable_error)?;
            let (source, _) = previous_checkout_source(&entry.message).ok_or_else(|| {
                previous_checkout_invalid_error(format!(
                    "{} entry {} has a malformed movement message",
                    entry.action, entry.id
                ))
            })?;
            let branch = Branch::find_branch_result_with_conn(&db, source, None)
                .await
                .map_err(map_branch_store_error)?;
            (entry, branch)
        }
    };
    let (source, _) = previous_checkout_source(&entry.message).ok_or_else(|| {
        previous_checkout_invalid_error(format!(
            "{} entry {} has a malformed movement message",
            entry.action, entry.id
        ))
    })?;

    if let Some(branch) = source_branch {
        if is_internal_switch_target(&branch.name) {
            return Err(SwitchError::InternalBranchBlocked(branch.name));
        }
        return Ok(PreviousCheckoutTarget::Branch {
            name: branch.name,
            commit: branch.commit,
        });
    }

    if detached_source_matches_old_oid(source, &entry.old_oid) {
        let commit =
            crate::internal::object_format::parse_repo_oid(&entry.old_oid).map_err(|error| {
                previous_checkout_invalid_error(format!(
                    "entry {} has an invalid old object ID: {error}",
                    entry.id
                ))
            })?;
        load_object::<git_internal::internal::object::commit::Commit>(&commit).map_err(
            |error| {
                previous_checkout_invalid_error(format!(
                    "entry {} points to an unreadable commit {commit}: {error}",
                    entry.id
                ))
            },
        )?;
        return Ok(PreviousCheckoutTarget::Detached { commit });
    }

    // The latest navigation record is authoritative. If its source branch was
    // deleted, do not silently fall through to an older movement.
    Err(previous_checkout_unavailable_error())
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedTrackedRemoteTarget {
    pub(crate) remote: String,
    pub(crate) remote_branch: String,
    #[allow(dead_code)]
    pub(crate) tracking_ref: String,
    pub(crate) commit: ObjectHash,
}

/// Tracking options (`--track[=direct|inherit]` / `--no-track`) threaded into
/// `run_switch_with_track_options` (`CSR2-13` / `#724` / `TC-2819`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SwitchTrackOptions {
    pub(crate) track: Option<branch::BranchTrackMode>,
    pub(crate) no_track: bool,
}

/// Outcome of resolving a plain `libra switch <branch>` argument.
#[derive(Debug, Clone)]
enum SwitchTarget {
    /// An existing local branch to switch to.
    Local(ResolvedSwitchBranch),
    /// No local branch existed, but the name uniquely matched one
    /// remote-tracking branch (Git's DWIM guess); create a tracking branch.
    GuessTracked(ResolvedTrackedRemoteTarget),
}

fn find_similar_branch_names(branch_name: &str, branches: &[Branch]) -> Vec<String> {
    let target_len = branch_name.chars().count();
    let mut best: Option<(usize, String)> = None;

    for branch in branches {
        if branch.name.chars().count().abs_diff(target_len) > 2 {
            continue;
        }

        let distance = levenshtein(&branch.name, branch_name);
        if distance > 2 {
            continue;
        }

        match &mut best {
            Some((best_distance, best_name))
                if distance < *best_distance
                    || (distance == *best_distance && branch.name < *best_name) =>
            {
                *best_distance = distance;
                *best_name = branch.name.clone();
            }
            None => best = Some((distance, branch.name.clone())),
            _ => {}
        }
    }

    best.into_iter().map(|(_, name)| name).collect()
}

async fn resolve_switch_branch_target(
    branch_name: &str,
    guess: bool,
    no_guess: bool,
    output: &OutputConfig,
) -> Result<SwitchTarget, SwitchError> {
    if is_internal_switch_target(branch_name) {
        return Err(SwitchError::InternalBranchBlocked(branch_name.to_string()));
    }
    if let Some(branch) = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(map_branch_store_error)?
    {
        return Ok(SwitchTarget::Local(ResolvedSwitchBranch {
            name: branch.name,
            commit: branch.commit,
        }));
    }
    // An explicit `remote/branch` (or `refs/remotes/...`) form resolves here.
    // Git's `switch` rejects that form with a hint to use `--track`, regardless
    // of the guess setting, so it stays an error even when guessing is enabled.
    if !Branch::search_branch_result(branch_name)
        .await
        .map_err(map_branch_store_error)?
        .is_empty()
    {
        return Err(SwitchError::GotRemoteBranch(branch_name.to_string()));
    }

    // DWIM: a bare name matching exactly one remote-tracking branch becomes a
    // new local tracking branch. The guess setting is resolved lazily here so a
    // malformed `checkout.guess` value never blocks switching to a branch that
    // already exists locally.
    if resolve_guess_enabled(guess, no_guess).await?
        && let Some(tracked) =
            find_guess_target(branch_name, NavigationCommand::Switch, output).await?
    {
        return Ok(SwitchTarget::GuessTracked(tracked));
    }

    let all_branches = Branch::list_branches_result(None)
        .await
        .map_err(map_branch_store_error)?;
    let similar = find_similar_branch_names(branch_name, &all_branches);
    Err(SwitchError::BranchNotFound {
        name: branch_name.to_string(),
        similar,
    })
}

/// Resolve whether DWIM guessing is enabled for this invocation.
///
/// `--guess`/`--no-guess` form a single last-on-CLI-wins toggle (clap
/// `overrides_with`), so at most one of the two booleans is ever set — which
/// matches Git, where the later flag wins. When neither flag is given, fall back
/// to `checkout.guess`, defaulting to `true`.
async fn resolve_guess_enabled(guess: bool, no_guess: bool) -> Result<bool, SwitchError> {
    if no_guess {
        return Ok(false);
    }
    if guess {
        return Ok(true);
    }
    if let Some(entry) = crate::internal::config::current_cli_config_override_last("checkout.guess")
    {
        return match entry.value.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => Err(SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "invalid checkout.guess configuration: invalid value '{}' for key 'checkout.guess': expected bool (true/false)",
                    entry.value
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("set checkout.guess to a boolean (true/false)."),
            )),
        };
    }
    let val = match crate::storage::runtime::detect_current_repo_backend().map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoReadFailed),
        )
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|err| {
                    SwitchError::DelegatedCli(
                        CliError::fatal(err.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
            ConfigKv::get_bool_with_store(&*store, "checkout.guess").await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            ConfigKv::get_bool_with_conn(&db, "checkout.guess").await
        }
    };
    match val {
        Ok(value) => Ok(value.unwrap_or(true)),
        Err(err) => Err(SwitchError::DelegatedCli(
            CliError::fatal(format!("invalid checkout.guess configuration: {err}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("set checkout.guess to a boolean (true/false)."),
        )),
    }
}

/// Read `checkout.defaultRemote`, used to break ties when several remotes carry
/// a branch with the guessed name.
async fn read_checkout_default_remote() -> Result<Option<String>, SwitchError> {
    if let Some(entry) =
        crate::internal::config::current_cli_config_override_last("checkout.defaultRemote")
    {
        return Ok(Some(entry.value));
    }
    match ConfigKv::get("checkout.defaultRemote").await {
        Ok(entry) => Ok(entry.map(|e| e.value)),
        Err(err) => Err(SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read checkout.defaultRemote: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )),
    }
}

/// Read `advice.checkoutAmbiguousRemoteBranchName` (defaulting to `true` when
/// unset) via case-insensitive cascaded config lookup (`-c` override -> local
/// -> global -> system, identical on SQLite and Redb).
async fn read_advice_checkout_ambiguous_remote() -> Result<bool, SwitchError> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "advice.checkoutAmbiguousRemoteBranchName",
    )
    .await
    .map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "failed to read advice.checkoutAmbiguousRemoteBranchName: {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    let Some(value) = raw else {
        return Ok(true);
    };
    if value.trim().is_empty() {
        return Ok(false);
    }
    crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "bad boolean config value '{value}' for 'advice.checkoutAmbiguousRemoteBranchName'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128),
        )
    })
}

/// Find the unique remote-tracking branch that a bare `branch_name` should DWIM
/// into. Returns `Ok(None)` when no remote carries the name, the matching target
/// when exactly one does (or `checkout.defaultRemote` resolves a tie), and
/// [`SwitchError::DelegatedCli`] when multiple remotes match with no
/// disambiguating default.
async fn find_guess_target(
    branch_name: &str,
    command: NavigationCommand,
    output: &OutputConfig,
) -> Result<Option<ResolvedTrackedRemoteTarget>, SwitchError> {
    let remotes = ConfigKv::all_remote_configs().await.map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read remote configuration: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let mut matches: Vec<(String, String, ObjectHash)> = Vec::new();
    for remote in &remotes {
        if let Some((tracking_ref, commit)) =
            find_remote_tracking_commit_and_ref(&remote.name, branch_name).await?
        {
            matches.push((remote.name.clone(), tracking_ref, commit));
        }
    }

    if matches.is_empty() {
        return Ok(None);
    }
    if matches.len() == 1 {
        let (remote, tracking_ref, commit) = matches.swap_remove(0);
        return Ok(Some(ResolvedTrackedRemoteTarget {
            remote,
            remote_branch: branch_name.to_string(),
            tracking_ref,
            commit,
        }));
    }

    // More than one remote carries the name: honour `checkout.defaultRemote`.
    if let Some(default_remote) = read_checkout_default_remote().await?
        && let Some(position) = matches
            .iter()
            .position(|(remote, _, _)| remote == &default_remote)
    {
        let (remote, tracking_ref, commit) = matches.swap_remove(position);
        return Ok(Some(ResolvedTrackedRemoteTarget {
            remote,
            remote_branch: branch_name.to_string(),
            tracking_ref,
            commit,
        }));
    }

    let mut remotes: Vec<String> = matches.into_iter().map(|(remote, _, _)| remote).collect();
    remotes.sort();
    let remote_list = remotes
        .iter()
        .map(|remote| format!("{remote}/{branch_name}"))
        .collect::<Vec<_>>()
        .join(", ");
    let advice_enabled = read_advice_checkout_ambiguous_remote().await?;
    let cmd_name = match command {
        NavigationCommand::Checkout => "checkout",
        NavigationCommand::Switch => "switch",
    };

    let mut err = CliError::fatal(format!(
        "'{branch_name}' matched multiple ({}) remote tracking branches: {remote_list}",
        remotes.len()
    ))
    .with_stable_code(StableErrorCode::ConflictOperationBlocked);

    if advice_enabled {
        if !output.quiet && !output.is_json() {
            eprintln!("hint: Branch name '{branch_name}' appears in multiple remotes:");
            for remote in &remotes {
                eprintln!("hint:   {remote}");
            }
            eprintln!("hint: If you meant to check out a remote tracking branch on <remote>,");
            eprintln!("hint: you can do so by fully qualifying the name with the --track option:");
            eprintln!("hint:");
            eprintln!("hint:     libra {cmd_name} --track <remote>/{branch_name}");
            eprintln!("hint:");
            eprintln!("hint: If you'd like to always have checkouts of an ambiguous name prefer");
            eprintln!("hint: one remote, e.g. the 'origin' remote, consider setting");
            eprintln!("hint: checkout.defaultRemote=origin in your config.");
            eprintln!(
                "hint: Disable this message with \"libra config set advice.checkoutAmbiguousRemoteBranchName false\""
            );
        } else if output.is_json() {
            err = err
                .with_hint(format!(
                    "use 'libra {cmd_name} --track <remote>/{branch_name}' to choose a remote explicitly"
                ))
                .with_hint("or configure 'checkout.defaultRemote' to disambiguate")
                .with_hint("or pass '--no-guess' to disable remote tracking branch matching");
        }
    }

    Err(SwitchError::DelegatedCli(err))
}

/// Resolve a bare branch name for `checkout` DWIM using the exact same
/// `checkout.guess`, all-remote scan, `checkout.defaultRemote`, and
/// multi-remote ambiguity rules as `switch` (`CSR-17`, `CSR-19`, `CSR2-11`, GC-02).
pub(crate) async fn resolve_checkout_dwim_remote(
    branch_name: &str,
    output: &OutputConfig,
) -> Result<Option<ResolvedTrackedRemoteTarget>, SwitchError> {
    if !resolve_guess_enabled(false, false).await? {
        return Ok(None);
    }
    find_guess_target(branch_name, NavigationCommand::Checkout, output).await
}

fn parse_remote_switch_target(target: &str) -> Result<(String, String), SwitchError> {
    if let Some(rest) = target.strip_prefix("refs/remotes/") {
        return match rest.split_once('/') {
            Some((remote_name, remote_branch_name)) => {
                Ok((remote_name.to_string(), remote_branch_name.to_string()))
            }
            None => Err(SwitchError::InvalidRemoteBranch(target.to_string())),
        };
    }
    if let Some((remote_name, remote_branch_name)) = target.split_once('/') {
        return Ok((remote_name.to_string(), remote_branch_name.to_string()));
    }
    Ok(("origin".to_string(), target.to_string()))
}

async fn resolve_tracked_remote_target(
    target: &str,
) -> Result<ResolvedTrackedRemoteTarget, SwitchError> {
    if let Some((remote_name, remote_branch_name, tracking_ref, commit)) =
        resolve_custom_fetch_remote_tracking_spec_with_ref(target).await?
    {
        if is_internal_switch_target(&remote_branch_name) {
            return Err(SwitchError::InternalBranchBlocked(remote_branch_name));
        }
        if Branch::find_branch_result(&remote_branch_name, None)
            .await
            .map_err(map_branch_store_error)?
            .is_some()
        {
            return Err(SwitchError::BranchAlreadyExists(remote_branch_name));
        }
        return Ok(ResolvedTrackedRemoteTarget {
            remote: remote_name,
            remote_branch: remote_branch_name,
            tracking_ref,
            commit,
        });
    }

    let (remote_name, remote_branch_name) = parse_remote_switch_target(target)?;

    if is_internal_switch_target(&remote_branch_name) {
        return Err(SwitchError::InternalBranchBlocked(remote_branch_name));
    }

    let (tracking_ref, commit) =
        find_remote_tracking_commit_and_ref(&remote_name, &remote_branch_name)
            .await?
            .ok_or_else(|| SwitchError::RemoteBranchNotFound {
                remote: remote_name.clone(),
                branch: remote_branch_name.clone(),
            })?;
    if Branch::find_branch_result(&remote_branch_name, None)
        .await
        .map_err(map_branch_store_error)?
        .is_some()
    {
        return Err(SwitchError::BranchAlreadyExists(remote_branch_name));
    }
    Ok(ResolvedTrackedRemoteTarget {
        remote: remote_name,
        remote_branch: remote_branch_name,
        tracking_ref,
        commit,
    })
}

fn match_refspec_pattern(pattern: &str, refname: &str) -> Option<String> {
    if let Some((pre, suf)) = pattern.split_once('*') {
        if suf.contains('*') {
            return None;
        }
        if refname.starts_with(pre)
            && refname.ends_with(suf)
            && refname.len() >= pre.len() + suf.len()
        {
            return Some(refname[pre.len()..refname.len() - suf.len()].to_string());
        }
        None
    } else if pattern == refname {
        Some(String::new())
    } else {
        None
    }
}

/// Map `refs/heads/<branch_name>` through a remote's `remote.<name>.fetch`
/// refspecs (supporting custom destinations like
/// `+refs/heads/*:refs/remotes/other_b/*`,
/// `+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*`,
/// `+refs/heads/*:refs/repo_d/*`, and negative `^...` exclusions; `CSR2-13`).
pub(crate) fn map_remote_head_through_fetch_refspecs(
    remote_name: &str,
    branch_name: &str,
    raw_refspecs: &[String],
) -> Vec<String> {
    let src_ref = format!("refs/heads/{branch_name}");
    if raw_refspecs.is_empty() {
        return vec![format!("refs/remotes/{remote_name}/{branch_name}")];
    }

    for raw in raw_refspecs {
        let trimmed = raw.trim();
        if let Some(neg) = trimmed.strip_prefix('^')
            && (match_refspec_pattern(neg, &src_ref).is_some() || neg == branch_name)
        {
            return Vec::new();
        }
    }

    let mut mapped = Vec::new();
    for raw in raw_refspecs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('^') {
            continue;
        }
        let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let Some((src_pat, dst_pat)) = body.split_once(':') else {
            continue;
        };
        if src_pat.is_empty() || dst_pat.is_empty() {
            continue;
        }
        let dest = if src_pat.contains('*') && dst_pat.contains('*') {
            match_refspec_pattern(src_pat, &src_ref)
                .map(|captured| dst_pat.replacen('*', &captured, 1))
        } else if src_pat == src_ref || src_pat == branch_name {
            Some(dst_pat.to_string())
        } else {
            None
        };
        if let Some(dest_ref) = dest
            && !mapped.contains(&dest_ref)
        {
            mapped.push(dest_ref);
        }
    }
    mapped
}

/// Reverse-map a local tracking ref (e.g. `refs/remotes/other_b/baz` or
/// `refs/repo_d/eggs`) back to the upstream short branch name (`baz` / `eggs`)
/// using a remote's `remote.<name>.fetch` refspecs (`CSR2-13`).
pub(crate) fn reverse_map_tracking_ref_through_fetch_refspecs(
    tracking_ref: &str,
    raw_refspecs: &[String],
) -> Option<String> {
    let negative_pats: Vec<&str> = raw_refspecs
        .iter()
        .filter_map(|raw| raw.trim().strip_prefix('^'))
        .collect();

    for raw in raw_refspecs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('^') {
            continue;
        }
        let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let Some((src_pat, dst_pat)) = body.split_once(':') else {
            continue;
        };
        if src_pat.is_empty() || dst_pat.is_empty() {
            continue;
        }
        let src_ref = if src_pat.contains('*') && dst_pat.contains('*') {
            match_refspec_pattern(dst_pat, tracking_ref)
                .map(|captured| src_pat.replacen('*', &captured, 1))
        } else if dst_pat == tracking_ref {
            Some(src_pat.to_string())
        } else {
            None
        };
        let Some(src_ref) = src_ref else {
            continue;
        };
        if negative_pats
            .iter()
            .any(|neg| match_refspec_pattern(neg, &src_ref).is_some())
        {
            continue;
        }
        if let Some(short) = src_ref.strip_prefix("refs/heads/")
            && !short.is_empty()
        {
            return Some(short.to_string());
        }
    }
    None
}

async fn read_remote_fetch_refspecs(remote_name: &str) -> Result<Vec<String>, SwitchError> {
    let prefix = format!("remote.{remote_name}.");
    let entries = ConfigKv::get_var_all_case_insensitive(&prefix, "fetch")
        .await
        .map_err(|err| {
            SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to read remote.{remote_name}.fetch configuration: {err}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
    Ok(entries.into_iter().map(|entry| entry.value).collect())
}

async fn resolve_ref_oid_for_tracking(
    remote_name: &str,
    full_ref: &str,
) -> Result<Option<ObjectHash>, SwitchError> {
    if let Some(rest) = full_ref.strip_prefix("refs/remotes/") {
        if let Some(branch) = Branch::find_branch_result(full_ref, Some(remote_name))
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some(branch.commit));
        }
        if let Some(branch) = Branch::find_branch_result(full_ref, None)
            .await
            .map_err(map_branch_store_error)?
        {
            return Ok(Some(branch.commit));
        }
        for (r_part, b_part) in crate::utils::util::remote_tracking_candidates(rest) {
            if let Some(branch) = Branch::find_branch_result(b_part, Some(r_part))
                .await
                .map_err(map_branch_store_error)?
            {
                return Ok(Some(branch.commit));
            }
            if let Some(branch) = Branch::find_branch_result(full_ref, Some(r_part))
                .await
                .map_err(map_branch_store_error)?
            {
                return Ok(Some(branch.commit));
            }
        }
    }
    Branch::resolve_full_ref_oid_result(full_ref)
        .await
        .map_err(map_branch_store_error)
}

async fn find_remote_tracking_commit_and_ref(
    remote_name: &str,
    remote_branch_name: &str,
) -> Result<Option<(String, ObjectHash)>, SwitchError> {
    let refspecs = read_remote_fetch_refspecs(remote_name).await?;
    let candidates =
        map_remote_head_through_fetch_refspecs(remote_name, remote_branch_name, &refspecs);
    for dest_ref in candidates {
        if let Some(commit) = resolve_ref_oid_for_tracking(remote_name, &dest_ref).await? {
            return Ok(Some((dest_ref, commit)));
        }
    }
    if refspecs.is_empty()
        && let Some(branch) = Branch::find_branch_result(remote_branch_name, Some(remote_name))
            .await
            .map_err(map_branch_store_error)?
    {
        return Ok(Some((
            format!("refs/remotes/{remote_name}/{remote_branch_name}"),
            branch.commit,
        )));
    }
    Ok(None)
}

async fn resolve_custom_fetch_remote_tracking_spec_with_ref(
    spec: &str,
) -> Result<Option<(String, String, String, ObjectHash)>, SwitchError> {
    let remotes = ConfigKv::all_remote_configs().await.map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read remote configuration: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    for remote in &remotes {
        if let Some(branch_part) = spec
            .strip_prefix(&remote.name)
            .and_then(|rest| rest.strip_prefix('/'))
            && !branch_part.is_empty()
            && let Some((tracking_ref, commit)) =
                find_remote_tracking_commit_and_ref(&remote.name, branch_part).await?
        {
            return Ok(Some((
                remote.name.clone(),
                branch_part.to_string(),
                tracking_ref,
                commit,
            )));
        }
    }

    let mut candidate_full_refs = Vec::new();
    if spec.starts_with("refs/") {
        candidate_full_refs.push(spec.to_string());
    } else {
        candidate_full_refs.push(format!("refs/remotes/{spec}"));
        candidate_full_refs.push(format!("refs/{spec}"));
    }
    for full_ref in candidate_full_refs {
        for remote in &remotes {
            let refspecs = read_remote_fetch_refspecs(&remote.name).await?;
            if refspecs.is_empty() {
                continue;
            }
            if let Some(upstream_branch) =
                reverse_map_tracking_ref_through_fetch_refspecs(&full_ref, &refspecs)
                && let Some(commit) = resolve_ref_oid_for_tracking(&remote.name, &full_ref).await?
            {
                return Ok(Some((
                    remote.name.clone(),
                    upstream_branch,
                    full_ref,
                    commit,
                )));
            }
        }
    }

    Ok(None)
}

/// Resolve a tracking spec (`<remote>/<branch>` or custom fetch-destination ref)
/// through configured `remote.<name>.fetch` refspecs (`CSR2-13` / `#724`).
pub(crate) async fn resolve_custom_fetch_remote_tracking_spec(
    spec: &str,
) -> Result<Option<(String, String, ObjectHash)>, SwitchError> {
    Ok(resolve_custom_fetch_remote_tracking_spec_with_ref(spec)
        .await?
        .map(|(remote, branch, _, commit)| (remote, branch, commit)))
}

fn internal_switch_invariant(message: impl Into<String>) -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal(message.into()).with_stable_code(StableErrorCode::InternalInvariant),
    )
}

async fn resolve_created_branch(branch_name: &str) -> Result<ResolvedSwitchBranch, SwitchError> {
    let branch = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(map_branch_store_error)?
        .ok_or_else(|| {
            internal_switch_invariant(format!(
                "failed to resolve newly created branch '{}'",
                branch_name
            ))
        })?;

    Ok(ResolvedSwitchBranch {
        name: branch.name,
        commit: branch.commit,
    })
}

async fn resolve_create_switch_target(
    branch_or_commit: Option<&str>,
) -> Result<Option<ObjectHash>, SwitchError> {
    match branch_or_commit {
        Some(target) => get_commit_base(target)
            .await
            .map(Some)
            .map_err(|_| SwitchError::DelegatedCli(invalid_branch_base_error(target))),
        None => Head::current_commit_result()
            .await
            .map_err(map_branch_store_error),
    }
}

fn repo_corrupt_switch_error(message: impl Into<String>) -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal(message.into()).with_stable_code(StableErrorCode::RepoCorrupt),
    )
}

fn target_index_for_commit(commit_id: &ObjectHash) -> Result<Index, SwitchError> {
    let commit: git_internal::internal::object::commit::Commit =
        load_object(commit_id).map_err(|e| {
            repo_corrupt_switch_error(format!("failed to inspect target commit {commit_id}: {e}"))
        })?;
    let tree: git_internal::internal::object::tree::Tree =
        load_object(&commit.tree_id).map_err(|e| {
            repo_corrupt_switch_error(format!(
                "failed to inspect target tree {}: {e}",
                commit.tree_id
            ))
        })?;

    // Build the path-only target index directly from tree entries without
    // loading blob objects so partial clones (`--filter=blob:none --sparse`)
    // never fail or trigger promisor fetches during preflight path checks.
    let items = tree.get_plain_items_with_mode().map_err(|e| {
        repo_corrupt_switch_error(format!("failed to inspect target tree state: {e}"))
    })?;
    let mut index = Index::new();
    for (rel_path, hash, mode) in items {
        let name = crate::utils::index_path::key_from_path(&rel_path).unwrap_or_else(|| {
            crate::utils::index_path::normalize(&util::path_to_string(&rel_path)).into_owned()
        });
        let mut entry = git_internal::internal::index::IndexEntry::new_from_blob(name, hash, 0);
        entry.mode = match mode {
            TreeItemMode::Blob => 0o100644,
            TreeItemMode::BlobExecutable => 0o100755,
            TreeItemMode::Link => 0o120000,
            TreeItemMode::Commit => 0o160000,
            TreeItemMode::Tree => 0o040000,
        };
        index.add(entry);
    }
    Ok(index)
}

#[derive(Debug, Default)]
pub(crate) struct SwitchTransitionPlan {
    /// Worktree-relative paths whose local staged/unstaged edits do not
    /// conflict with the `HEAD -> target` tree transition and must be carried
    /// over untouched in both the working tree and index (`CSR-18`, `CSR-20`).
    pub(crate) preserve_paths: HashSet<PathBuf>,
}

fn commit_tree_entry_map(
    commit_id: &ObjectHash,
) -> Result<HashMap<PathBuf, (ObjectHash, TreeItemMode)>, SwitchError> {
    let commit: git_internal::internal::object::commit::Commit =
        load_object(commit_id).map_err(|e| {
            repo_corrupt_switch_error(format!("failed to inspect commit {commit_id}: {e}"))
        })?;
    let tree: git_internal::internal::object::tree::Tree =
        load_object(&commit.tree_id).map_err(|e| {
            repo_corrupt_switch_error(format!("failed to inspect tree {}: {e}", commit.tree_id))
        })?;
    let items = tree.get_plain_items_with_mode().map_err(|e| {
        repo_corrupt_switch_error(format!("failed to inspect tree {}: {e}", commit.tree_id))
    })?;
    Ok(items
        .into_iter()
        .map(|(path, hash, mode)| (path, (hash, mode)))
        .collect())
}

fn ensure_index_has_no_unmerged_entries(index: &Index) -> Result<(), SwitchError> {
    let has_unmerged = (1u8..=3).any(|stage| !index.tracked_entries(stage).is_empty());
    if has_unmerged {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal("you need to resolve your current index first")
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("resolve conflicted paths or pass '--force' to discard them"),
        ));
    }
    Ok(())
}

/// Resolve the current HEAD commit including non-`refs/heads/*` symbolic HEAD
/// targets (e.g. `HEAD -> refs/foo` or `HEAD -> refs/remotes/origin/branch1`,
/// `RBT-04` / `DEFER-SY-05` / `TC-0347`) and `refs/heads/*` symref targets.
pub(crate) async fn resolve_current_head_commit_including_non_heads()
-> Result<Option<ObjectHash>, SwitchError> {
    match Head::current_result()
        .await
        .map_err(map_branch_store_error)?
    {
        Head::Detached(oid) => Ok(Some(oid)),
        Head::Branch(name) if name.starts_with("refs/") => {
            Branch::resolve_full_ref_oid_result(&name)
                .await
                .map_err(map_branch_store_error)
        }
        Head::Branch(name) => Branch::find_branch_or_symref_result(&name, None)
            .await
            .map(|opt| opt.map(|b| b.commit))
            .map_err(map_branch_store_error),
    }
}

/// Analyze a non-force `HEAD -> target_commit` transition using Git's 2-way
/// merge rules (`CSR-15a`, `CSR-18`, `CSR-20`, `CSR2-03`, `CSR2-12`):
/// - When `head_commit` is `None` (unborn or D/F-colliding unborn `HEAD`),
///   `head_tree` is treated as empty: staged-only paths absent from
///   `target_commit` (without D/F collisions) are placed into `preserve_paths`
///   so they stay staged, and index entries already matching `target_commit`
///   are absorbed (preserving any unstaged worktree edit on them).
/// - Local staged/unstaged edits on paths unchanged between `HEAD` and
///   `target_commit` (with no D/F collision against `target_commit`) are
///   collected into `preserve_paths` and carried over untouched.
/// - Local edits on paths changed between `HEAD` and `target_commit`, or
///   colliding with a D/F transition, are rejected with `LBR-CONFLICT-002`
///   listing the conflicting paths.
/// - Untracked files that would be overwritten by `target_commit` are rejected
///   with `LBR-CONFLICT-002`.
async fn plan_two_way_switch(
    head_commit: Option<ObjectHash>,
    target_commit: ObjectHash,
) -> Result<SwitchTransitionPlan, SwitchError> {
    let index_path = path::index();
    let current_index = if index_path.exists() {
        Index::load(&index_path).map_err(|err| SwitchError::StatusCheck(err.to_string()))?
    } else {
        Index::new()
    };
    ensure_index_has_no_unmerged_entries(&current_index)?;

    let unstaged =
        status::changes_to_be_staged().map_err(|err| SwitchError::StatusCheck(err.to_string()))?;
    let head_tree_snapshot = match head_commit {
        Some(oid) => Some(
            status::load_head_tree_snapshot(&oid)
                .map_err(|err| SwitchError::StatusCheck(err.to_string()))?,
        ),
        None => None,
    };
    let staged =
        status::changes_to_be_committed_with_head(&current_index, head_tree_snapshot.as_ref());

    let head_tree = match head_commit {
        Some(oid) => commit_tree_entry_map(&oid)?,
        None => HashMap::new(),
    };
    let target_tree = commit_tree_entry_map(&target_commit)?;
    let ignore_case = path_case::effective_ignore_case()
        .await
        .map_err(|error| SwitchError::StatusCheck(error.to_string()))?;

    let unstaged_dirty: HashSet<PathBuf> = unstaged
        .modified
        .iter()
        .chain(unstaged.deleted.iter())
        .cloned()
        .collect();

    let mut dirty_paths: HashSet<PathBuf> = HashSet::new();
    for path in staged
        .new
        .iter()
        .chain(staged.modified.iter())
        .chain(staged.deleted.iter())
        .chain(unstaged.modified.iter())
        .chain(unstaged.deleted.iter())
    {
        dirty_paths.insert(path.clone());
    }
    for entry in current_index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            dirty_paths.insert(PathBuf::from(&entry.name));
        }
    }

    let same_commit = head_commit == Some(target_commit);
    let mut preserve_paths: HashSet<PathBuf> = HashSet::new();
    let mut conflicting_paths: Vec<PathBuf> = Vec::new();
    for dirty in dirty_paths {
        if same_commit {
            // CSR2-12 (#723): when `HEAD == target_commit`, the tree does not
            // change at all — preserve every staged and unstaged modification
            // (including staged D/F replacements) untouched.
            preserve_paths.insert(dirty);
            continue;
        }
        let head_entry = head_tree.get(&dirty);
        let target_entry = target_tree.get(&dirty);
        let df_collision = target_tree.keys().any(|target_path| {
            target_path != &dirty
                && worktree::paths_conflict_with_ignore_case(&dirty, target_path, ignore_case)
        });
        if head_entry == target_entry && !df_collision {
            preserve_paths.insert(dirty);
            continue;
        }
        // Git 2-way merge rule: when the staged index entry (excluding
        // intent-to-add placeholders) already equals `target_commit` with no
        // D/F collision, the path is cleanly absorbed into `target_commit`; if
        // the working tree has an unstaged edit on that matching entry, add it
        // to `preserve_paths` so the worktree modification survives untouched.
        if !df_collision {
            let index_entry = crate::utils::index_path::key_from_path(&dirty)
                .and_then(|key| current_index.get(&key, 0))
                .filter(|entry| !entry.flags.intent_to_add)
                .map(|entry| (entry.hash, entry.mode));
            let target_normalized = target_entry.map(|(hash, mode)| {
                let mode_bits = match mode {
                    TreeItemMode::Blob => 0o100644u32,
                    TreeItemMode::BlobExecutable => 0o100755u32,
                    TreeItemMode::Link => 0o120000u32,
                    TreeItemMode::Commit => 0o160000u32,
                    TreeItemMode::Tree => 0o040000u32,
                };
                (*hash, mode_bits)
            });
            if index_entry == target_normalized {
                if unstaged_dirty.contains(&dirty) {
                    preserve_paths.insert(dirty);
                }
                continue;
            }
        }
        conflicting_paths.push(dirty);
    }

    if !conflicting_paths.is_empty() {
        conflicting_paths.sort();
        let list = conflicting_paths
            .iter()
            .map(|p| format!("\t{}", util::path_to_string(p)))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "Your local changes to the following files would be overwritten by checkout:\n{list}"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint("Please commit your changes or stash them before you switch branches."),
        ));
    }

    ensure_no_untracked_overwrite_with_preserve(target_commit, &preserve_paths)?;

    Ok(SwitchTransitionPlan { preserve_paths })
}

/// Working-tree precondition before switching to `target_commit`. Without
/// `--force`, applies Git's 2-way merge carry-over for both committed `HEAD`
/// (same or different commit) and unborn/D/F `HEAD` (`head_commit == None`),
/// preserving non-conflicting local/staged edits and rejecting conflicting or
/// untracked-overwrite paths (`CSR-15a`, `CSR-18`, `CSR-20`, `CSR2-03`,
/// `CSR2-12`). With `--force`, local tracked changes and D/F-blocking entries
/// may be replaced while exact untracked file overwrites and non-empty gitlink
/// directories remain guarded.
pub(crate) async fn ensure_switch_clean_or_force_with_plan(
    force: bool,
    target_commit: ObjectHash,
    _output: &OutputConfig,
) -> Result<SwitchTransitionPlan, SwitchError> {
    let plan = if force {
        ensure_no_untracked_overwrite_for_force(target_commit)?;
        SwitchTransitionPlan::default()
    } else {
        let head_commit = resolve_current_head_commit_including_non_heads().await?;
        plan_two_way_switch(head_commit, target_commit).await?
    };
    // Creation/reset callers must reject unsafe restores before changing refs.
    restore::preflight_worktree_restore_to_commit_with_options(
        &target_commit,
        force,
        &plan.preserve_paths,
    )
    .await
    .map_err(CliError::from)?;
    Ok(plan)
}

pub(crate) fn ensure_no_untracked_overwrite(target_commit: ObjectHash) -> Result<(), SwitchError> {
    let empty_preserve = HashSet::new();
    ensure_no_untracked_overwrite_with_preserve(target_commit, &empty_preserve)
}

fn effective_ignore_case_for_switch() -> Result<bool, SwitchError> {
    let workdir = util::try_working_dir().map_err(|error| {
        SwitchError::StatusCheck(format!("failed to locate working tree: {error}"))
    })?;
    path_case::effective_ignore_case_for_dir_sync(&workdir)
        .map_err(|error| SwitchError::StatusCheck(error.to_string()))
}

fn ensure_no_untracked_overwrite_with_preserve(
    target_commit: ObjectHash,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<(), SwitchError> {
    let current_index =
        Index::load(path::index()).map_err(|err| SwitchError::StatusCheck(err.to_string()))?;
    let untracked_paths =
        worktree::untracked_workdir_paths(&current_index).map_err(SwitchError::StatusCheck)?;
    let mut target_index = target_index_for_commit(&target_commit)?;
    for path in preserve_paths {
        if let Some(path_key) = crate::utils::index_path::key_from_path(path) {
            target_index.remove(&path_key, 0);
        }
    }

    let ignore_case = effective_ignore_case_for_switch()?;
    if let Some(conflict) = worktree::untracked_overwrite_path_with_ignore_case(
        &untracked_paths,
        &target_index,
        ignore_case,
    ) {
        return Err(SwitchError::UntrackedOverwrite(
            conflict.display().to_string(),
        ));
    }

    Ok(())
}

/// Under `--force`, exact untracked file overwrites (`untracked == tracked`)
/// are still refused while D/F collisions (`dir` file/symlink vs `dir/file` or
/// `destdir/u.txt` vs `destdir`) are allowed so `--force` can unlink blocking
/// files/symlinks (`CSR-14`, `CSR-29`) and replace non-empty non-submodule
/// directories (`CSR-30`).
pub(crate) fn ensure_no_untracked_overwrite_for_force(
    target_commit: ObjectHash,
) -> Result<(), SwitchError> {
    let current_index =
        Index::load(path::index()).map_err(|err| SwitchError::StatusCheck(err.to_string()))?;
    let untracked_paths =
        worktree::untracked_workdir_paths(&current_index).map_err(SwitchError::StatusCheck)?;
    let target_index = target_index_for_commit(&target_commit)?;
    let target_tracked: Vec<PathBuf> = target_index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| PathBuf::from(&entry.name))
        .collect();
    let ignore_case = effective_ignore_case_for_switch()?;
    for untracked in untracked_paths {
        if target_tracked
            .iter()
            .any(|target| worktree::paths_equal_with_ignore_case(&untracked, target, ignore_case))
        {
            return Err(SwitchError::UntrackedOverwrite(
                untracked.display().to_string(),
            ));
        }
    }
    Ok(())
}

pub async fn execute(args: SwitchArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. When a branch or commit change will occur, validates a
/// clean working-tree state before switching, creating, or detaching HEAD.
/// No-op "already on" cases return before the cleanliness check.
pub async fn execute_safe(args: SwitchArgs, output: &OutputConfig) -> CliResult<()> {
    let track_opts = SwitchTrackOptions {
        track: args.track,
        no_track: args.no_track,
    };
    execute_safe_with_track_options(args, track_opts, output).await
}

/// Entry point accepting full `SwitchTrackOptions` (`--track=direct|inherit` /
/// `--no-track`, `CSR2-13` / `#724` / `TC-2819`).
pub(crate) async fn execute_safe_with_track_options(
    args: SwitchArgs,
    track_opts: SwitchTrackOptions,
    output: &OutputConfig,
) -> CliResult<()> {
    let result = run_switch_with_track_options(args, track_opts, output)
        .await
        .map_err(CliError::from)?;
    if !result.already_on {
        let old = result.previous_commit.clone().unwrap_or_else(|| {
            ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
        });
        run_advisory_repo_hook(
            RepoHook::PostCheckout,
            &[old, result.commit.clone(), "1".to_string()],
            None,
            output,
        )
        .await;
    }
    render_switch_output(&result, output)?;
    if !result.already_on {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_SWITCH).await;
    }
    Ok(())
}

async fn run_switch_with_track_options(
    args: SwitchArgs,
    track_opts: SwitchTrackOptions,
    output: &OutputConfig,
) -> Result<SwitchOutput, SwitchError> {
    let SwitchArgs {
        no_progress: _,
        branch,
        create,
        force_create,
        orphan,
        detach,
        track: _,
        no_track: _,
        force,
        ignore_other_worktrees,
        guess,
        no_guess,
    } = args;
    let (previous_branch, previous_commit) = current_switch_state().await?;

    if let Some(new_branch_name) = create {
        validate_new_branch_request(&new_branch_name, branch.as_deref(), false).await?;
        let planned_tracking = branch::plan_checkout_branch_tracking(
            &new_branch_name,
            branch.as_deref(),
            track_opts.track,
            track_opts.no_track,
        )
        .await
        .map_err(SwitchError::DelegatedCli)?;
        let plan = match resolve_create_switch_target(branch.as_deref()).await? {
            Some(target_commit) => {
                ensure_switch_clean_or_force_with_plan(force, target_commit, output).await?
            }
            None => {
                ensure_clean_status(output).await?;
                SwitchTransitionPlan::default()
            }
        };

        branch::create_branch_safe(new_branch_name.clone(), branch).await?;
        let created_branch = resolve_created_branch(&new_branch_name).await?;
        // A freshly created branch cannot be checked out in another worktree.
        let commit = move_to_resolved_branch_with_options(
            created_branch,
            NavigationCommand::Switch,
            output,
            false,
            force,
            &plan.preserve_paths,
        )
        .await?;
        let tracking = if let Some(planned) = planned_tracking.as_ref() {
            let mut upstream_output = output.clone();
            if output.is_json() {
                upstream_output.quiet = true;
            }
            branch::apply_planned_branch_upstream(&new_branch_name, planned, &upstream_output)
                .await
                .map_err(SwitchError::DelegatedCli)?;
            Some(SwitchTrackingInfo {
                remote: planned.remote.clone(),
                remote_branch: planned.merge.clone(),
            })
        } else {
            None
        };
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(new_branch_name),
            commit: commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking,
        });
    }

    if let Some(new_branch_name) = force_create {
        validate_new_branch_request(&new_branch_name, branch.as_deref(), true).await?;
        let existing = Branch::find_branch_result(&new_branch_name, None)
            .await
            .map_err(map_branch_store_error)?;
        if let Some(existing) = &existing
            && Some(existing.name.as_str()) == previous_branch.as_deref()
        {
            return Err(SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "cannot force-create the currently checked-out branch '{}'",
                    new_branch_name
                ))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            ));
        }
        let planned_tracking = branch::plan_checkout_branch_tracking(
            &new_branch_name,
            branch.as_deref(),
            track_opts.track,
            track_opts.no_track,
        )
        .await
        .map_err(SwitchError::DelegatedCli)?;
        let Some(target_commit) = resolve_create_switch_target(branch.as_deref()).await? else {
            // CSR-22 (#1030): `switch -C <branch>` on an unborn repository
            // with no explicit start-point retargets unborn HEAD to `<branch>`
            // while preserving the index and working tree.
            if existing.is_some() {
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "cannot reset existing branch '{}' to an unborn HEAD",
                        new_branch_name
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }
            let all_local = Branch::list_branches_result(None)
                .await
                .map_err(map_branch_store_error)?;
            let new_prefix = format!("{new_branch_name}/");
            if all_local.iter().any(|b| {
                b.name.starts_with(&new_prefix)
                    || new_branch_name.starts_with(&format!("{}/", b.name))
            }) {
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "cannot create branch '{new_branch_name}': conflicts with an existing branch path"
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }
            let checked_out = Head::branch_checked_out_elsewhere_result(&new_branch_name)
                .await
                .map_err(|error| {
                    SwitchError::WorktreeConflict(
                        CliError::fatal(format!(
                            "cannot determine whether branch '{new_branch_name}' is checked out in \
                             another worktree: {error}"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt),
                    )
                })?;
            if let Some(other) = checked_out {
                return Err(SwitchError::WorktreeConflict(
                    CliError::fatal(format!(
                        "branch '{new_branch_name}' is already checked out at worktree '{other}'"
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }
            switch_head_to_unborn_branch(&new_branch_name, NavigationCommand::Switch).await?;
            return Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: Some(new_branch_name),
                commit: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
                created: true,
                detached: false,
                unborn: true,
                already_on: false,
                tracking: None,
            });
        };
        let plan = ensure_switch_clean_or_force_with_plan(force, target_commit, output).await?;
        branch::reset_branch_safe(new_branch_name.clone(), branch).await?;
        let created_branch = resolve_created_branch(&new_branch_name).await?;
        // A freshly (re)created branch cannot be checked out in another worktree.
        let commit = move_to_resolved_branch_with_options(
            created_branch,
            NavigationCommand::Switch,
            output,
            false,
            force,
            &plan.preserve_paths,
        )
        .await?;
        let tracking = if let Some(planned) = planned_tracking.as_ref() {
            let mut upstream_output = output.clone();
            if output.is_json() {
                upstream_output.quiet = true;
            }
            branch::apply_planned_branch_upstream(&new_branch_name, planned, &upstream_output)
                .await
                .map_err(SwitchError::DelegatedCli)?;
            Some(SwitchTrackingInfo {
                remote: planned.remote.clone(),
                remote_branch: planned.merge.clone(),
            })
        } else {
            None
        };
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(new_branch_name),
            commit: commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking,
        });
    }

    if let Some(track_mode) = track_opts.track {
        let target = branch.ok_or(SwitchError::MissingTrackTarget)?;
        let tracked_target = resolve_tracked_remote_target(&target).await?;
        let plan =
            ensure_switch_clean_or_force_with_plan(force, tracked_target.commit, output).await?;

        let tracked = switch_to_tracked_remote_branch(
            tracked_target,
            Some(track_mode),
            track_opts.no_track,
            output,
            force,
            &plan.preserve_paths,
        )
        .await?;
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(tracked.local_branch),
            commit: tracked.commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking: tracked.tracking,
        });
    }

    if let Some(new_branch_name) = orphan {
        if let Some(start_point) = branch {
            return Err(SwitchError::DelegatedCli(
                CliError::command_usage("switch --orphan does not accept a start-point")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(format!(
                        "run 'libra switch --orphan {new_branch_name}' without '{start_point}'."
                    )),
            ));
        }
        return switch_to_orphan_branch(
            new_branch_name,
            previous_branch,
            previous_commit,
            NavigationCommand::Switch,
            force,
            output,
        )
        .await;
    }

    let previous_target = if branch.as_deref() == Some("-") {
        Some(resolve_previous_checkout_target().await?)
    } else {
        None
    };

    if detach {
        if branch.is_none() {
            let Some(commit) = previous_commit.as_deref() else {
                return Err(SwitchError::UnbornHead);
            };
            let commit_hash = crate::internal::object_format::parse_repo_oid(commit)
                .map_err(|error| SwitchError::CommitResolve(error.to_string()))?;
            detach_head_in_place(commit_hash, NavigationCommand::Switch, None).await?;
            return Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: None,
                commit: commit_hash.to_string(),
                created: false,
                detached: true,
                unborn: false,
                already_on: false,
                tracking: None,
            });
        }
        let target = branch.ok_or(SwitchError::MissingDetachTarget)?;
        let commit_base = match previous_target {
            Some(PreviousCheckoutTarget::Branch { commit, .. })
            | Some(PreviousCheckoutTarget::Detached { commit }) => commit,
            None => get_commit_base(&target)
                .await
                .map_err(|e| SwitchError::CommitResolve(e.to_string()))?,
        };
        let plan = ensure_switch_clean_or_force_with_plan(force, commit_base, output).await?;

        let commit = move_to_commit_with_options(
            commit_base,
            NavigationCommand::Switch,
            output,
            force,
            &plan.preserve_paths,
            Some(target.as_str()),
        )
        .await?;
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: None,
            commit: commit.to_string(),
            created: false,
            detached: true,
            unborn: false,
            already_on: false,
            tracking: None,
        });
    }

    let branch = branch.ok_or(SwitchError::MissingBranchName)?;
    let target = match previous_target {
        Some(PreviousCheckoutTarget::Branch { name, commit }) => {
            SwitchTarget::Local(ResolvedSwitchBranch { name, commit })
        }
        Some(PreviousCheckoutTarget::Detached { commit }) => {
            let plan = ensure_switch_clean_or_force_with_plan(force, commit, output).await?;
            let commit = move_to_commit_with_options(
                commit,
                NavigationCommand::Switch,
                output,
                force,
                &plan.preserve_paths,
                None,
            )
            .await?;
            return Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: None,
                commit: commit.to_string(),
                created: false,
                detached: true,
                unborn: false,
                already_on: false,
                tracking: None,
            });
        }
        None => resolve_switch_branch_target(&branch, guess, no_guess, output).await?,
    };
    match target {
        SwitchTarget::Local(target_branch) => {
            if !force && previous_branch.as_deref() == Some(target_branch.name.as_str()) {
                return Ok(SwitchOutput {
                    previous_branch,
                    previous_commit: previous_commit.clone(),
                    branch: Some(target_branch.name),
                    commit: target_branch.commit.to_string(),
                    created: false,
                    detached: false,
                    unborn: false,
                    already_on: true,
                    tracking: None,
                });
            }

            let plan =
                ensure_switch_clean_or_force_with_plan(force, target_branch.commit, output).await?;

            let branch = target_branch.name.clone();
            let already_on = previous_branch.as_deref() == Some(branch.as_str());
            let commit = move_to_resolved_branch_with_options(
                target_branch,
                NavigationCommand::Switch,
                output,
                ignore_other_worktrees,
                force,
                &plan.preserve_paths,
            )
            .await?;
            Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: Some(branch),
                commit: commit.to_string(),
                created: false,
                detached: false,
                unborn: false,
                already_on,
                tracking: None,
            })
        }
        SwitchTarget::GuessTracked(tracked_target) => {
            let plan = ensure_switch_clean_or_force_with_plan(force, tracked_target.commit, output)
                .await?;
            let tracked = switch_to_tracked_remote_branch(
                tracked_target,
                track_opts.track,
                track_opts.no_track,
                output,
                force,
                &plan.preserve_paths,
            )
            .await?;
            Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: Some(tracked.local_branch),
                commit: tracked.commit.to_string(),
                created: true,
                detached: false,
                unborn: false,
                already_on: false,
                tracking: tracked.tracking,
            })
        }
    }
}

/// Check status before changing branches and return a typed error on failure.
///
/// When uncommitted or unstaged changes are detected, this prints the current
/// status summary (via `status::execute`) unless the caller requested quiet or
/// structured output, then returns the corresponding [`SwitchError`] variant.
pub async fn ensure_clean_status(output: &OutputConfig) -> Result<(), SwitchError> {
    ensure_clean_status_internal(None, output).await
}

/// Like [`ensure_clean_status`], but also rejects untracked files that the
/// target commit would overwrite during the branch/commit change.
pub async fn ensure_clean_status_for_commit(
    target_commit: ObjectHash,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    ensure_clean_status_internal(Some(target_commit), output).await
}

async fn ensure_clean_status_internal(
    target_commit: Option<ObjectHash>,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    let unstaged = match status::changes_to_be_staged() {
        Ok(c) => c,
        Err(err) => {
            return Err(SwitchError::StatusCheck(err.to_string()));
        }
    };
    if !unstaged.deleted.is_empty() || !unstaged.modified.is_empty() {
        if !output.quiet && !output.is_json() {
            status::execute(StatusArgs::default()).await;
        }
        return Err(SwitchError::DirtyUnstaged);
    }

    let staged = match status::changes_to_be_committed_safe().await {
        Ok(c) => c,
        Err(err) => {
            return Err(SwitchError::StatusCheck(err.to_string()));
        }
    };
    if !staged.is_empty() {
        if !output.quiet && !output.is_json() {
            status::execute(StatusArgs::default()).await;
        }
        return Err(SwitchError::DirtyUncommitted);
    }

    if let Some(target_commit) = target_commit {
        ensure_no_untracked_overwrite(target_commit)?;
    }

    Ok(())
}

struct TrackedSwitchResult {
    local_branch: String,
    commit: ObjectHash,
    tracking: Option<SwitchTrackingInfo>,
}

async fn switch_to_tracked_remote_branch(
    target: ResolvedTrackedRemoteTarget,
    track_mode: Option<branch::BranchTrackMode>,
    no_track: bool,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<TrackedSwitchResult, SwitchError> {
    let local_branch = target.remote_branch.clone();
    let planned_tracking = branch::plan_dwim_branch_tracking(
        &local_branch,
        &target.remote,
        &target.remote_branch,
        track_mode,
        no_track,
    )
    .await
    .map_err(SwitchError::DelegatedCli)?;

    if let Some(competing_oid) = branch::branch_create_race_competing_oid() {
        Branch::create_branch_exclusive(&local_branch, &competing_oid, None, None)
            .await
            .map_err(|error| match error {
                repo_branch::BranchStoreError::AlreadyExists(name) => {
                    SwitchError::BranchAlreadyExists(name)
                }
                error => SwitchError::BranchCreate {
                    branch: local_branch.clone(),
                    detail: error.to_string(),
                },
            })?;
    }
    Branch::create_branch_exclusive(&local_branch, &target.commit.to_string(), None, None)
        .await
        .map_err(|error| match error {
            repo_branch::BranchStoreError::AlreadyExists(name) => {
                SwitchError::BranchAlreadyExists(name)
            }
            error => SwitchError::BranchCreate {
                branch: local_branch.clone(),
                detail: error.to_string(),
            },
        })?;
    let commit = move_to_resolved_branch_with_options(
        ResolvedSwitchBranch {
            name: local_branch.clone(),
            commit: target.commit,
        },
        NavigationCommand::Switch,
        output,
        // A freshly created tracking branch cannot be checked out elsewhere.
        false,
        force,
        preserve_paths,
    )
    .await?;
    let tracking = if let Some(planned) = planned_tracking.as_ref() {
        let mut upstream_output = output.clone();
        if output.is_json() {
            upstream_output.quiet = true;
        }
        branch::apply_planned_branch_upstream(&local_branch, planned, &upstream_output)
            .await
            .map_err(SwitchError::DelegatedCli)?;
        Some(SwitchTrackingInfo {
            remote: planned.remote.clone(),
            remote_branch: planned.merge.clone(),
        })
    } else {
        None
    };
    Ok(TrackedSwitchResult {
        local_branch,
        commit,
        tracking,
    })
}

const MAX_ORPHAN_RECOVERY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ORPHAN_RECOVERY_ENTRIES: usize = 100_000;
const MAX_ORPHAN_RECOVERY_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;
#[cfg(test)]
const ORPHAN_RECOVERY_DIR_NAME: &str = "switch-orphan-recovery";
#[cfg(all(test, unix))]
const ORPHAN_STAGING_DIR_NAME: &str = "switch-orphan-staging";
static ORPHAN_ARTIFACT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
enum OrphanCapturedEntryKind {
    Missing,
    File {
        blob_file: String,
        mode: Option<u32>,
    },
    Symlink {
        #[cfg(not(windows))]
        target_bytes: Vec<u8>,
        #[cfg(windows)]
        target_wide: Vec<u16>,
        #[cfg(windows)]
        is_dir: bool,
    },
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq, Eq)]
struct OrphanCapturedEntry {
    path: String,
    kind: OrphanCapturedEntryKind,
}

#[derive(Serialize)]
struct OrphanRecoveryManifestRef<'a> {
    previous_branch: Option<&'a str>,
    previous_commit: Option<&'a str>,
    index_existed: bool,
    entries: &'a [OrphanCapturedEntry],
}

#[cfg(all(test, unix))]
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct OrphanRecoveryManifest {
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    index_existed: bool,
    entries: Vec<OrphanCapturedEntry>,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OrphanUnixStatIdentity {
    dev: u64,
    ino: u64,
    size: i64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrphanUnixIdentity {
    Missing,
    File(OrphanUnixStatIdentity),
    Symlink(OrphanUnixStatIdentity),
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum OrphanUnixExpected {
    Missing,
    File(OrphanUnixStatIdentity),
    Symlink {
        stat: OrphanUnixStatIdentity,
        target_bytes: Vec<u8>,
    },
}

#[cfg(unix)]
enum OrphanStageError {
    Blocked(String),
    BlockedPreserveArtifacts(String),
    Io(std::io::Error),
}

struct OrphanRecoveryRecord {
    dir: std::path::PathBuf,
    entries: Vec<OrphanCapturedEntry>,
    #[cfg(unix)]
    identities: Vec<OrphanUnixIdentity>,
    #[cfg(unix)]
    staged_dir_fd: Option<std::fs::File>,
    #[cfg(unix)]
    staged_names: Vec<Option<String>>,
}

struct BoundedCountingWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
}

impl<W> BoundedCountingWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            written: 0,
            limit,
        }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: std::io::Write> std::io::Write for BoundedCountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.written);
        if (buf.len() as u64) > remaining {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "orphan recovery manifest exceeded the {}-byte limit",
                    self.limit
                ),
            ));
        }
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn json_encoded_str_len(s: &str) -> u64 {
    let mut len: u64 = 2;
    for b in s.bytes() {
        len = len.saturating_add(match b {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        });
    }
    len
}

#[cfg(unix)]
fn json_encoded_u8_slice_len(bytes: &[u8]) -> u64 {
    let mut len: u64 = 2;
    if !bytes.is_empty() {
        len = len.saturating_add((bytes.len() - 1) as u64);
    }
    for &b in bytes {
        len = len.saturating_add(if b < 10 {
            1
        } else if b < 100 {
            2
        } else {
            3
        });
    }
    len
}

fn decimal_digits_u32(mut n: u32) -> u64 {
    let mut digits = 1u64;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn orphan_manifest_header_bytes(
    previous_branch: Option<&str>,
    previous_commit: Option<&str>,
    index_existed: bool,
) -> u64 {
    let branch_len = previous_branch.map_or(4, json_encoded_str_len);
    let commit_len = previous_commit.map_or(4, json_encoded_str_len);
    let bool_len = if index_existed { 4 } else { 5 };
    // `{"previous_branch":` (19) + `,"previous_commit":` (19)
    // + `,"index_existed":` (17) + `,"entries":[` (12) + `]}` (2) = 69
    69u64
        .saturating_add(branch_len)
        .saturating_add(commit_len)
        .saturating_add(bool_len)
}

fn orphan_entry_manifest_bytes_missing(rel_path: &str, is_first: bool) -> u64 {
    let comma = u64::from(!is_first);
    // `{"path":` (8) + path + `,"kind":"Missing"}` (18) = 26
    26u64
        .saturating_add(json_encoded_str_len(rel_path))
        .saturating_add(comma)
}

fn orphan_entry_manifest_bytes_file(
    rel_path: &str,
    blob_file: &str,
    mode: Option<u32>,
    is_first: bool,
) -> u64 {
    let comma = u64::from(!is_first);
    let mode_len = mode.map_or(4, decimal_digits_u32);
    // `{"path":` (8) + path + `,"kind":{"File":{"blob_file":` (29) + blob
    // + `,"mode":` (8) + mode + `}}}` (3) = 48
    48u64
        .saturating_add(json_encoded_str_len(rel_path))
        .saturating_add(json_encoded_str_len(blob_file))
        .saturating_add(mode_len)
        .saturating_add(comma)
}

#[cfg(not(windows))]
fn orphan_entry_manifest_bytes_symlink(rel_path: &str, target_bytes: &[u8], is_first: bool) -> u64 {
    let comma = u64::from(!is_first);
    // `{"path":` (8) + path + `,"kind":{"Symlink":{"target_bytes":` (35)
    // + target_bytes + `}}}` (3) = 46
    46u64
        .saturating_add(json_encoded_str_len(rel_path))
        .saturating_add(json_encoded_u8_slice_len(target_bytes))
        .saturating_add(comma)
}

#[cfg(windows)]
fn json_encoded_u16_slice_len(units: &[u16]) -> u64 {
    let mut len: u64 = 2;
    if !units.is_empty() {
        len = len.saturating_add((units.len() - 1) as u64);
    }
    for &u in units {
        len = len.saturating_add(decimal_digits_u32(u32::from(u)));
    }
    len
}

#[cfg(windows)]
fn orphan_entry_manifest_bytes_symlink(
    rel_path: &str,
    target_wide: &[u16],
    is_dir: bool,
    is_first: bool,
) -> u64 {
    let comma = u64::from(!is_first);
    let bool_len = if is_dir { 4 } else { 5 };
    // `{"path":` (8) + path + `,"kind":{"Symlink":{"target_wide":` (34)
    // + target_wide + `,"is_dir":` (10) + bool + `}}}` (3) = 55
    55u64
        .saturating_add(json_encoded_str_len(rel_path))
        .saturating_add(json_encoded_u16_slice_len(target_wide))
        .saturating_add(bool_len)
        .saturating_add(comma)
}

fn parse_orphan_tracked_path(
    rel_path: &str,
) -> Result<(Vec<std::ffi::OsString>, std::ffi::OsString), SwitchError> {
    use std::path::{Component, Path};

    let mut components = Path::new(rel_path).components();
    let Some(first) = components.next() else {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal("refusing to clear empty tracked path in index")
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    };
    let Component::Normal(first_seg) = first else {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "refusing to clear unsafe tracked path '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    };
    if first_seg.to_string_lossy().eq_ignore_ascii_case(".libra") {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "refusing to clear tracked path inside repository metadata directory: '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    let mut parts = vec![first_seg.to_os_string()];
    for comp in components {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            _ => {
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "refusing to clear unsafe tracked path '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                ));
            }
        }
    }
    let leaf = parts.pop().ok_or_else(|| {
        SwitchError::DelegatedCli(
            CliError::fatal("refusing to clear empty tracked path in index")
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        )
    })?;
    Ok((parts, leaf))
}

fn symlink_ancestor_blocked_error(ancestor: &std::path::Path, rel_path: &str) -> SwitchError {
    SwitchError::DelegatedCli(
        CliError::fatal(format!(
            "refusing to traverse symbolic link ancestor '{}' while clearing '{}'",
            ancestor.display(),
            rel_path
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
    )
}

fn remove_dir_all_ignoring_not_found(dir: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn format_orphan_cleanup_warning(
    dir: &std::path::Path,
    label: &str,
    err: &std::io::Error,
) -> String {
    format!(
        "failed to remove {label} directory '{}' (sensitive snapshot files may remain on disk): {err}",
        dir.display()
    )
}

fn cleanup_orphan_artifact_dir(dir: &std::path::Path, label: &str) {
    if let Err(err) = remove_dir_all_ignoring_not_found(dir) {
        crate::utils::error::emit_warning(format_orphan_cleanup_warning(dir, label, &err));
    }
}

#[cfg(unix)]
mod orphan_unix {
    use std::{
        ffi::{CStr, CString, OsStr, OsString},
        fs,
        io::{self, Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd, RawFd},
            unix::{
                ffi::OsStrExt,
                fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            },
        },
        path::{Path, PathBuf},
        sync::atomic::Ordering,
        time::SystemTime,
    };

    use super::{ORPHAN_ARTIFACT_COUNTER, OrphanUnixStatIdentity};

    pub(super) struct UnlinkAtGuard {
        dir_fd: RawFd,
        name: CString,
        armed: bool,
    }

    impl UnlinkAtGuard {
        pub(super) fn new(dir_fd: RawFd, name: CString) -> Self {
            Self {
                dir_fd,
                name,
                armed: true,
            }
        }

        pub(super) fn disarm(&mut self) {
            self.armed = false;
        }
    }

    impl Drop for UnlinkAtGuard {
        fn drop(&mut self) {
            if self.armed {
                // SAFETY: caller guarantees `dir_fd` outlives this guard and
                // `self.name` is a single NUL-terminated component name.
                unsafe {
                    libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                }
            }
        }
    }

    pub(super) fn to_cstr(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path component contains interior NUL byte",
            )
        })
    }

    pub(super) fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `fd` is a valid open file descriptor and `st` points to writable `libc::stat`.
        let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn stat_identity(st: &libc::stat) -> OrphanUnixStatIdentity {
        OrphanUnixStatIdentity {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
            size: st.st_size as i64,
            mtime_sec: st.st_mtime as i64,
            mtime_nsec: st.st_mtime_nsec as i64,
        }
    }

    pub(super) fn fstatat_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<libc::stat> {
        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `dir_fd` is a valid directory fd, `name` is a valid C string,
        // and `st` points to writable `libc::stat` storage.
        let rc = unsafe {
            libc::fstatat(
                dir_fd,
                name.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    pub(super) fn openat_dir_nofollow(dir_fd: RawFd, name: &CStr) -> io::Result<fs::File> {
        // SAFETY: `dir_fd` is an open directory fd and `name` is a single
        // NUL-terminated entry name. `O_DIRECTORY | O_NOFOLLOW` never follows symlinks.
        let raw = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly opened directory descriptor.
        Ok(unsafe { fs::File::from_raw_fd(raw) })
    }

    pub(super) fn readlinkat_bytes(dir_fd: RawFd, name: &CStr) -> io::Result<Vec<u8>> {
        let mut cap = 256usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `dir_fd` is a valid directory fd, `name` is a valid C string,
            // and `buf` has `cap` writable bytes.
            let n = unsafe {
                libc::readlinkat(
                    dir_fd,
                    name.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let len = n as usize;
            if len < buf.len() {
                buf.truncate(len);
                return Ok(buf);
            }
            if cap >= 64 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "symbolic link target exceeds 64 KiB limit",
                ));
            }
            cap *= 2;
        }
    }

    pub(super) fn openat_reg_readonly_nohang(dir_fd: RawFd, name: &CStr) -> io::Result<fs::File> {
        // SAFETY: `dir_fd` is a pinned directory fd, `name` is a single entry name,
        // and `O_NOFOLLOW | O_NONBLOCK` prevents symlink traversal and FIFO hangs.
        let raw = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly opened descriptor.
        let file = unsafe { fs::File::from_raw_fd(raw) };
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "entry is not a regular file",
            ));
        }
        // Clear `O_NONBLOCK` now that the descriptor is verified to be a regular file.
        // SAFETY: `file` is a valid open regular-file descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if flags & libc::O_NONBLOCK != 0 {
            // SAFETY: clearing `O_NONBLOCK` on a valid open regular-file descriptor.
            let rc =
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(file)
    }

    pub(super) fn ensure_private_dir(path: &Path) -> io::Result<fs::File> {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        let dir = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // Enforce 0o700 even if the directory pre-existed with looser permissions
        // or the process umask differed.
        // SAFETY: `dir` is a valid pinned no-follow directory descriptor.
        let rc = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(dir)
    }

    pub(super) fn create_new_private_subdir(
        parent_fd: &fs::File,
        name: &CStr,
    ) -> io::Result<fs::File> {
        // SAFETY: `parent_fd` is a pinned directory fd and `name` is a single entry name.
        let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name.as_ptr(), 0o700) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let dir = openat_dir_nofollow(parent_fd.as_raw_fd(), name)?;
        // SAFETY: `dir` is a valid pinned directory descriptor.
        let chmod_rc = unsafe { libc::fchmod(dir.as_raw_fd(), 0o700) };
        if chmod_rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(dir)
    }

    pub(super) fn create_private_file_in_dir(dir_fd: RawFd, name: &CStr) -> io::Result<fs::File> {
        // SAFETY: `dir_fd` is a pinned directory fd and `name` is a single entry name.
        // `O_CREAT | O_EXCL | O_NOFOLLOW` with mode 0o600 ensures owner-only permissions
        // from the instant the inode is created.
        let raw = unsafe {
            libc::openat(
                dir_fd,
                name.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a newly created file descriptor.
        let file = unsafe { fs::File::from_raw_fd(raw) };
        // Explicitly tighten to 0o600 in case process umask masked owner bits oddly.
        // SAFETY: `file` is a valid open file descriptor.
        let chmod_rc = unsafe { libc::fchmod(file.as_raw_fd(), 0o600) };
        if chmod_rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }

    pub(super) fn write_private_file_in_dir(
        dir_fd: RawFd,
        name: &CStr,
        bytes: &[u8],
    ) -> io::Result<()> {
        let mut file = create_private_file_in_dir(dir_fd, name)?;
        file.write_all(bytes)?;
        file.flush()?;
        if crate::utils::atomic_write::sync_data_enabled() {
            file.sync_data()?;
        }
        Ok(())
    }

    pub(super) fn write_private_json_atomic_bounded_in_dir<T: serde::Serialize>(
        dir_fd: RawFd,
        final_name: &CStr,
        tmp_name: &CStr,
        value: &T,
        max_bytes: u64,
    ) -> io::Result<()> {
        let mut guard = UnlinkAtGuard::new(dir_fd, tmp_name.to_owned());
        let file = create_private_file_in_dir(dir_fd, tmp_name)?;
        let mut writer = super::BoundedCountingWriter::new(io::BufWriter::new(file), max_bytes);
        serde_json::to_writer(&mut writer, value).map_err(|err| {
            if err.is_io() {
                io::Error::from(err)
            } else {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to serialize orphan recovery manifest: {err}"),
                )
            }
        })?;
        writer.flush()?;
        let file = writer
            .into_inner()
            .into_inner()
            .map_err(|err| err.into_error())?;
        if crate::utils::atomic_write::sync_data_enabled() {
            file.sync_data()?;
        }
        drop(file);
        // SAFETY: `dir_fd` is a pinned directory fd and both names are single components.
        let rc = unsafe { libc::renameat(dir_fd, tmp_name.as_ptr(), dir_fd, final_name.as_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        guard.disarm();
        Ok(())
    }

    pub(super) enum PinnedParentLookup {
        Found {
            parent_fd: fs::File,
            ancestors: Vec<(fs::File, CString)>,
        },
        Missing,
        SymlinkAncestor(PathBuf),
    }

    pub(super) fn lookup_pinned_parent_dir(
        root_fd: &fs::File,
        parents: &[OsString],
    ) -> io::Result<PinnedParentLookup> {
        let mut cur = root_fd.try_clone()?;
        let mut ancestors = Vec::with_capacity(parents.len());
        let mut rel = PathBuf::new();
        for seg in parents {
            rel.push(seg);
            let c_seg = to_cstr(seg)?;
            match openat_dir_nofollow(cur.as_raw_fd(), &c_seg) {
                Ok(next) => {
                    ancestors.push((cur, c_seg));
                    cur = next;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    return Ok(PinnedParentLookup::Missing);
                }
                Err(err)
                    if err.raw_os_error() == Some(libc::ELOOP)
                        || err.kind() == io::ErrorKind::NotADirectory =>
                {
                    match fstatat_nofollow(cur.as_raw_fd(), &c_seg) {
                        Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFLNK => {
                            return Ok(PinnedParentLookup::SymlinkAncestor(rel));
                        }
                        Err(stat_err) if stat_err.kind() == io::ErrorKind::NotFound => {
                            return Ok(PinnedParentLookup::Missing);
                        }
                        _ => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            }
        }
        Ok(PinnedParentLookup::Found {
            parent_fd: cur,
            ancestors,
        })
    }

    pub(super) fn ensure_pinned_parent_dir_for_restore(
        root_fd: &fs::File,
        parents: &[OsString],
        rel_path: &str,
    ) -> Result<fs::File, String> {
        let mut cur = root_fd
            .try_clone()
            .map_err(|err| format!("failed to clone workdir root fd for '{rel_path}': {err}"))?;
        let mut rel = PathBuf::new();
        for seg in parents {
            rel.push(seg);
            let c_seg = to_cstr(seg)
                .map_err(|err| format!("invalid path component for '{rel_path}': {err}"))?;
            // SAFETY: `cur` is a pinned directory fd and `c_seg` is a single component.
            let mk_rc = unsafe { libc::mkdirat(cur.as_raw_fd(), c_seg.as_ptr(), 0o777) };
            if mk_rc != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "failed to recreate parent dir '{}' for '{rel_path}': {err}",
                        rel.display()
                    ));
                }
            }
            cur = openat_dir_nofollow(cur.as_raw_fd(), &c_seg).map_err(|err| {
                if err.raw_os_error() == Some(libc::ELOOP) {
                    format!(
                        "refusing to traverse symbolic link ancestor '{}' while restoring '{rel_path}'",
                        rel.display()
                    )
                } else {
                    format!(
                        "failed to pin parent dir '{}' for '{rel_path}': {err}",
                        rel.display()
                    )
                }
            })?;
        }
        Ok(cur)
    }

    pub(super) fn prune_empty_parent_dirs_pinned(ancestors: Vec<(fs::File, CString)>) {
        for (dir_fd, name) in ancestors.into_iter().rev() {
            // SAFETY: `dir_fd` is a pinned no-follow directory fd and `name` is a
            // single component name. `AT_REMOVEDIR` only removes empty directories
            // and never follows symlinks.
            let rc =
                unsafe { libc::unlinkat(dir_fd.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) };
            if rc != 0 {
                break;
            }
        }
    }

    fn rollback_clobber_refused_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "refusing to overwrite concurrently created worktree entry during rollback",
        )
    }

    /// Move `src_name` in `src_dir_fd` to `dst_name` in `dst_dir_fd` without
    /// ever replacing an existing entry at `dst_name`.
    pub(super) fn renameat_noreplace(
        src_dir_fd: RawFd,
        src_name: &CStr,
        dst_dir_fd: RawFd,
        dst_name: &CStr,
    ) -> io::Result<()> {
        match fstatat_nofollow(dst_dir_fd, dst_name) {
            Ok(_) => return Err(rollback_clobber_refused_error()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: both directory fds and single-component C strings are valid.
            // `RENAME_NOREPLACE` atomically fails with `EEXIST` if `dst_name` exists.
            let rc = unsafe {
                libc::renameat2(
                    src_dir_fd,
                    src_name.as_ptr(),
                    dst_dir_fd,
                    dst_name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(rollback_clobber_refused_error());
            }
            if !matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) {
                return Err(err);
            }
        }

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        {
            // SAFETY: both directory fds and single-component C strings are valid.
            // `RENAME_EXCL` atomically fails with `EEXIST` if `dst_name` exists.
            let rc = unsafe {
                libc::renameatx_np(
                    src_dir_fd,
                    src_name.as_ptr(),
                    dst_dir_fd,
                    dst_name.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(rollback_clobber_refused_error());
            }
            if !matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP)
            ) {
                return Err(err);
            }
        }

        // Portable POSIX atomic no-replace fallback: `linkat(..., 0)` never
        // follows symlinks and atomically fails with `EEXIST` if `dst_name` exists.
        // SAFETY: both directory fds and single-component C strings are valid.
        let link_rc = unsafe {
            libc::linkat(
                src_dir_fd,
                src_name.as_ptr(),
                dst_dir_fd,
                dst_name.as_ptr(),
                0,
            )
        };
        if link_rc == 0 {
            // SAFETY: `src_dir_fd` and `src_name` are valid single-component entries.
            let unlink_rc = unsafe { libc::unlinkat(src_dir_fd, src_name.as_ptr(), 0) };
            if unlink_rc != 0 {
                let unlink_err = io::Error::last_os_error();
                if unlink_err.kind() != io::ErrorKind::NotFound {
                    return Err(unlink_err);
                }
            }
            return Ok(());
        }
        let link_err = io::Error::last_os_error();
        if link_err.kind() == io::ErrorKind::AlreadyExists {
            return Err(rollback_clobber_refused_error());
        }
        if !matches!(
            link_err.raw_os_error(),
            Some(libc::EPERM | libc::EOPNOTSUPP | libc::EXDEV)
        ) {
            return Err(link_err);
        }

        // Filesystem supports neither no-replace rename nor hard links: fall back to
        // atomic `symlinkat` / `openat(O_CREAT | O_EXCL | O_NOFOLLOW)` copy + unlink.
        let src_st = fstatat_nofollow(src_dir_fd, src_name)?;
        match src_st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                let target_bytes = readlinkat_bytes(src_dir_fd, src_name)?;
                let c_target = CString::new(target_bytes).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "symlink target contains interior NUL byte",
                    )
                })?;
                restore_symlink_noreplace_in_dir(dst_dir_fd, dst_name, &c_target)?;
            }
            libc::S_IFREG => {
                let mut src = openat_reg_readonly_nohang(src_dir_fd, src_name)?;
                let meta = src.metadata()?;
                let mode = meta.permissions().mode();
                let modified = meta.modified().ok();
                // SAFETY: `dst_dir_fd` and `dst_name` are valid; `O_CREAT | O_EXCL | O_NOFOLLOW`
                // atomically refuses to overwrite any existing entry.
                let raw = unsafe {
                    libc::openat(
                        dst_dir_fd,
                        dst_name.as_ptr(),
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        0o600 as libc::c_uint,
                    )
                };
                if raw < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::AlreadyExists {
                        return Err(rollback_clobber_refused_error());
                    }
                    return Err(err);
                }
                // SAFETY: `raw` is a newly created file descriptor.
                let mut dst = unsafe { fs::File::from_raw_fd(raw) };
                let mut dst_guard = UnlinkAtGuard::new(dst_dir_fd, dst_name.to_owned());
                io::copy(&mut src, &mut dst)?;
                dst.flush()?;
                // SAFETY: `dst` is a valid open regular-file descriptor.
                let chmod_rc =
                    unsafe { libc::fchmod(dst.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
                if chmod_rc != 0 {
                    return Err(io::Error::last_os_error());
                }
                if let Some(mtime) = modified {
                    dst.set_modified(mtime)?;
                }
                dst_guard.disarm();
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to restore non-regular worktree entry",
                ));
            }
        }
        // SAFETY: `src_dir_fd` and `src_name` are valid single-component entries.
        let unlink_rc = unsafe { libc::unlinkat(src_dir_fd, src_name.as_ptr(), 0) };
        if unlink_rc != 0 {
            let unlink_err = io::Error::last_os_error();
            if unlink_err.kind() != io::ErrorKind::NotFound {
                return Err(unlink_err);
            }
        }
        Ok(())
    }

    pub(super) fn atomic_restore_regular_file_in_dir(
        parent_fd: RawFd,
        leaf: &CStr,
        src: &mut fs::File,
        mode: Option<u32>,
        modified: Option<SystemTime>,
    ) -> io::Result<()> {
        match fstatat_nofollow(parent_fd, leaf) {
            Ok(_) => return Err(rollback_clobber_refused_error()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        let pid = std::process::id();
        let create_mode: libc::mode_t = if mode.is_some() { 0o600 } else { 0o666 };
        let mut created = None;
        for _ in 0..64 {
            let seq = ORPHAN_ARTIFACT_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = CString::new(format!(".libra-orphan-restore-{pid}-{seq}"))
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
            // SAFETY: `parent_fd` is a pinned directory fd and `tmp_name` is a single
            // entry name created exclusively without following symlinks.
            let raw = unsafe {
                libc::openat(
                    parent_fd,
                    tmp_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    create_mode as libc::c_uint,
                )
            };
            if raw >= 0 {
                // SAFETY: `raw` is a newly created descriptor.
                let file = unsafe { fs::File::from_raw_fd(raw) };
                created = Some((file, tmp_name));
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        let (mut dst, tmp_name) = created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "failed to allocate unique rollback temp file",
            )
        })?;
        let mut guard = UnlinkAtGuard::new(parent_fd, tmp_name.clone());
        io::copy(src, &mut dst)?;
        dst.flush()?;
        if let Some(bits) = mode {
            // SAFETY: `dst` is a valid open regular-file descriptor.
            let rc = unsafe { libc::fchmod(dst.as_raw_fd(), (bits & 0o7777) as libc::mode_t) };
            if rc != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if let Some(mtime) = modified {
            dst.set_modified(mtime)?;
        }
        drop(dst);
        renameat_noreplace(parent_fd, &tmp_name, parent_fd, leaf)?;
        guard.disarm();
        Ok(())
    }

    pub(super) fn restore_symlink_noreplace_in_dir(
        parent_fd: RawFd,
        leaf: &CStr,
        target: &CStr,
    ) -> io::Result<()> {
        // SAFETY: `parent_fd` is a pinned directory fd; `target` and `leaf` are
        // valid NUL-terminated C strings. `symlinkat` atomically creates `leaf`
        // and fails with `EEXIST` without overwriting any existing entry.
        let rc = unsafe { libc::symlinkat(target.as_ptr(), parent_fd, leaf.as_ptr()) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::AlreadyExists {
                return Err(rollback_clobber_refused_error());
            }
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn copy_bounded_to_private_file(
        src: &mut fs::File,
        dst: &mut fs::File,
        remaining: u64,
        max_bytes: u64,
    ) -> Result<u64, io::Error> {
        let mut limited = src.take(remaining.saturating_add(1));
        let mut buf = [0u8; 64 * 1024];
        let mut copied: u64 = 0;
        loop {
            let n = limited.read(&mut buf)?;
            if n == 0 {
                break;
            }
            copied = copied.saturating_add(n as u64);
            if copied > remaining {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("orphan recovery snapshot exceeded the {max_bytes}-byte limit"),
                ));
            }
            dst.write_all(&buf[..n])?;
        }
        dst.flush()?;
        if crate::utils::atomic_write::sync_data_enabled() {
            dst.sync_data()?;
        }
        Ok(copied)
    }
}

#[cfg(not(unix))]
fn check_no_symlink_ancestor(workdir: &std::path::Path, rel_path: &str) -> Result<(), SwitchError> {
    use std::{fs, io, path::PathBuf};

    let (parents, _leaf) = parse_orphan_tracked_path(rel_path)?;
    if parents.is_empty() {
        return Ok(());
    }
    let mut cur = workdir.to_path_buf();
    let mut rel = PathBuf::new();
    for seg in &parents {
        cur.push(seg);
        rel.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(symlink_ancestor_blocked_error(&rel, rel_path));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to inspect ancestor '{}' of '{}': {err}",
                        rel.display(),
                        rel_path
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
        }
    }
    Ok(())
}

fn collect_orphan_delete_targets(
    workdir: &std::path::Path,
    index: &Index,
) -> Result<Vec<String>, SwitchError> {
    use std::io;

    #[cfg(unix)]
    let root_fd = crate::utils::beneath::open_root(workdir).map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "failed to open working tree root '{}': {err}",
                workdir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let mut targets = Vec::new();
    for entry in index.tracked_entries(0) {
        let (parents, leaf) = parse_orphan_tracked_path(&entry.name)?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;

            let parent_lookup =
                orphan_unix::lookup_pinned_parent_dir(&root_fd, &parents).map_err(|err| {
                    SwitchError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to inspect ancestors of '{}': {err}",
                            entry.name
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                    )
                })?;
            let parent_fd = match parent_lookup {
                orphan_unix::PinnedParentLookup::SymlinkAncestor(ancestor) => {
                    return Err(symlink_ancestor_blocked_error(&ancestor, &entry.name));
                }
                orphan_unix::PinnedParentLookup::Missing => {
                    if entry.mode == 0o160000 {
                        continue;
                    }
                    targets.push(entry.name.clone());
                    continue;
                }
                orphan_unix::PinnedParentLookup::Found { parent_fd, .. } => parent_fd,
            };

            if entry.mode == 0o160000 {
                let c_leaf = orphan_unix::to_cstr(&leaf).map_err(|err| {
                    SwitchError::DelegatedCli(
                        CliError::fatal(format!("invalid gitlink path '{}': {err}", entry.name))
                            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                    )
                })?;
                match orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
                    Ok(st) if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR => {
                        let dir_fd =
                            orphan_unix::openat_dir_nofollow(parent_fd.as_raw_fd(), &c_leaf)
                                .map_err(|err| {
                                    SwitchError::DelegatedCli(
                                        CliError::fatal(format!(
                                            "failed to inspect gitlink directory '{}': {err}",
                                            entry.name
                                        ))
                                        .with_stable_code(StableErrorCode::IoReadFailed),
                                    )
                                })?;
                        let mut dir_entries =
                            crate::utils::beneath::read_dir_fd(dir_fd).map_err(|err| {
                                SwitchError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "failed to inspect gitlink directory '{}': {err}",
                                        entry.name
                                    ))
                                    .with_stable_code(StableErrorCode::IoReadFailed),
                                )
                            })?;
                        if dir_entries.next().is_some() {
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(format!(
                                    "refusing to remove non-empty gitlink directory '{}'",
                                    entry.name
                                ))
                                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                                .with_hint(
                                    "move or remove nested files inside the gitlink directory before retrying",
                                ),
                            ));
                        }
                        // Empty gitlink directory: exclude from file deletion set per ADR-I1045-01.
                        continue;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        continue;
                    }
                    Ok(_) => {
                        // Non-directory entry at gitlink path: safe to remove as file/symlink.
                    }
                    Err(err) => {
                        return Err(SwitchError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to inspect gitlink path '{}': {err}",
                                entry.name
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        ));
                    }
                }
            }
        }

        #[cfg(not(unix))]
        {
            use std::fs;

            let _ = (&parents, &leaf);
            check_no_symlink_ancestor(workdir, &entry.name)?;

            let abs = workdir.join(&entry.name);
            if entry.mode == 0o160000 {
                match fs::symlink_metadata(&abs) {
                    Ok(meta) if meta.file_type().is_dir() => {
                        let mut dir_entries = fs::read_dir(&abs).map_err(|err| {
                            SwitchError::DelegatedCli(
                                CliError::fatal(format!(
                                    "failed to inspect gitlink directory '{}': {err}",
                                    entry.name
                                ))
                                .with_stable_code(StableErrorCode::IoReadFailed),
                            )
                        })?;
                        if dir_entries.next().is_some() {
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(format!(
                                    "refusing to remove non-empty gitlink directory '{}'",
                                    entry.name
                                ))
                                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                                .with_hint(
                                    "move or remove nested files inside the gitlink directory before retrying",
                                ),
                            ));
                        }
                        // Empty gitlink directory: exclude from file deletion set per ADR-I1045-01.
                        continue;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        continue;
                    }
                    Ok(_) => {
                        // Non-directory entry at gitlink path: safe to remove as file/symlink.
                    }
                    Err(err) => {
                        return Err(SwitchError::DelegatedCli(
                            CliError::fatal(format!(
                                "failed to inspect gitlink path '{}': {err}",
                                entry.name
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                        ));
                    }
                }
            }
        }

        targets.push(entry.name.clone());
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

fn sync_file_if_enabled(path: &std::path::Path) -> std::io::Result<()> {
    if crate::utils::atomic_write::sync_data_enabled() {
        // On Windows FlushFileBuffers requires GENERIC_WRITE; File::open only
        // requests GENERIC_READ and fails with access denied. The caller syncs
        // a freshly created temporary index, which is writable.
        #[cfg(windows)]
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        #[cfg(not(windows))]
        let file = std::fs::File::open(path)?;
        file.sync_data()?;
    }
    Ok(())
}

fn sync_parent_dir_if_enabled(path: &std::path::Path) -> std::io::Result<()> {
    if crate::utils::atomic_write::sync_data_enabled()
        && let Some(parent) = path.parent()
    {
        #[cfg(unix)]
        {
            if let Ok(dir) = std::fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
        }
    }
    Ok(())
}

fn publish_empty_index_atomically(index_path: &std::path::Path) -> std::io::Result<()> {
    let mut tmp_os = index_path.as_os_str().to_os_string();
    tmp_os.push(".orphan.tmp");
    let tmp_path = std::path::PathBuf::from(tmp_os);

    let empty = Index::new();
    if let Err(err) = empty.save(&tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(std::io::Error::other(format!(
            "failed to write temporary empty index '{}': {err}",
            tmp_path.display()
        )));
    }
    if let Err(err) = sync_file_if_enabled(&tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, index_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    sync_parent_dir_if_enabled(index_path)?;
    Ok(())
}

fn restore_original_index_bytes(
    index_path: &std::path::Path,
    orig_index_bytes: Option<&[u8]>,
) -> std::io::Result<()> {
    match orig_index_bytes {
        Some(bytes) => crate::utils::atomic_write::write_atomic(
            index_path,
            bytes,
            crate::utils::atomic_write::sync_data_enabled(),
        ),
        None => match std::fs::remove_file(index_path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        },
    }
}

struct PopulatedOrphanRecovery {
    entries: Vec<OrphanCapturedEntry>,
    #[cfg(unix)]
    identities: Vec<OrphanUnixIdentity>,
    #[cfg(unix)]
    staged_dir_fd: std::fs::File,
}

fn write_orphan_recovery_record(
    storage_dir: &std::path::Path,
    workdir: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    previous_branch: Option<&str>,
    previous_commit: Option<&str>,
) -> Result<OrphanRecoveryRecord, SwitchError> {
    write_orphan_recovery_record_with_limits(
        storage_dir,
        workdir,
        delete_targets,
        orig_index_bytes,
        previous_branch,
        previous_commit,
        MAX_ORPHAN_RECOVERY_BYTES,
        MAX_ORPHAN_RECOVERY_ENTRIES,
        MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_orphan_recovery_record_with_limits(
    storage_dir: &std::path::Path,
    workdir: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    previous_branch: Option<&str>,
    previous_commit: Option<&str>,
    max_bytes: u64,
    max_entries: usize,
    max_manifest_bytes: u64,
) -> Result<OrphanRecoveryRecord, SwitchError> {
    use std::sync::atomic::Ordering;

    if delete_targets.len() > max_entries {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "orphan recovery snapshot entry count ({}) exceeds the maximum of {max_entries} entries",
                delete_targets.len()
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }

    let header_bytes =
        orphan_manifest_header_bytes(previous_branch, previous_commit, orig_index_bytes.is_some());
    if header_bytes > max_manifest_bytes {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "orphan recovery manifest exceeded the {max_manifest_bytes}-byte limit"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    if header_bytes > max_bytes {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
        ));
    }

    let base_dir = storage_dir.join("switch-orphan-recovery");
    let seq = ORPHAN_ARTIFACT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let run_id = format!(
        "run-{}-{}-{seq}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let run_dir = base_dir.join(&run_id);

    let mut created_run_dir = false;
    let result = populate_orphan_recovery_record(
        &base_dir,
        &run_id,
        &run_dir,
        workdir,
        delete_targets,
        orig_index_bytes,
        previous_branch,
        previous_commit,
        max_bytes,
        max_manifest_bytes,
        &mut created_run_dir,
    );
    match result {
        Ok(populated) => Ok(OrphanRecoveryRecord {
            dir: run_dir,
            #[cfg(unix)]
            staged_names: vec![None; populated.entries.len()],
            entries: populated.entries,
            #[cfg(unix)]
            identities: populated.identities,
            #[cfg(unix)]
            staged_dir_fd: Some(populated.staged_dir_fd),
        }),
        Err(err) => {
            if created_run_dir {
                cleanup_orphan_artifact_dir(&run_dir, "partial orphan recovery");
            }
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn populate_orphan_recovery_record(
    base_dir: &std::path::Path,
    run_id: &str,
    run_dir: &std::path::Path,
    workdir: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    previous_branch: Option<&str>,
    previous_commit: Option<&str>,
    max_bytes: u64,
    max_manifest_bytes: u64,
    created_run_dir: &mut bool,
) -> Result<PopulatedOrphanRecovery, SwitchError> {
    use std::io;

    let write_err = |msg: String| -> SwitchError {
        SwitchError::DelegatedCli(
            CliError::fatal(msg).with_stable_code(StableErrorCode::IoWriteFailed),
        )
    };
    let blocked_err = |msg: String| -> SwitchError {
        SwitchError::DelegatedCli(
            CliError::fatal(msg).with_stable_code(StableErrorCode::ConflictOperationBlocked),
        )
    };
    let charge_entry_manifest = |manifest_bytes: &mut u64,
                                 total_bytes: &mut u64,
                                 entry_manifest_bytes: u64|
     -> Result<(), SwitchError> {
        if entry_manifest_bytes > max_manifest_bytes.saturating_sub(*manifest_bytes) {
            return Err(blocked_err(format!(
                "orphan recovery manifest exceeded the {max_manifest_bytes}-byte limit"
            )));
        }
        if entry_manifest_bytes > max_bytes.saturating_sub(*total_bytes) {
            return Err(write_err(format!(
                "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
            )));
        }
        *manifest_bytes = manifest_bytes.saturating_add(entry_manifest_bytes);
        *total_bytes = total_bytes.saturating_add(entry_manifest_bytes);
        Ok(())
    };

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::{fd::AsRawFd, unix::fs::PermissionsExt},
        };

        let base_dir_fd = orphan_unix::ensure_private_dir(base_dir).map_err(|err| {
            write_err(format!(
                "failed to create orphan recovery base directory '{}': {err}",
                base_dir.display()
            ))
        })?;
        let c_run_id = CString::new(run_id).map_err(|err| {
            write_err(format!("invalid orphan recovery run id '{run_id}': {err}"))
        })?;
        let run_dir_fd =
            orphan_unix::create_new_private_subdir(&base_dir_fd, &c_run_id).map_err(|err| {
                write_err(format!(
                    "failed to create orphan recovery directory '{}': {err}",
                    run_dir.display()
                ))
            })?;
        *created_run_dir = true;
        let files_dir_fd =
            orphan_unix::create_new_private_subdir(&run_dir_fd, c"files").map_err(|err| {
                write_err(format!(
                    "failed to create orphan recovery files directory '{}': {err}",
                    run_dir.join("files").display()
                ))
            })?;
        let staged_dir_fd = orphan_unix::create_new_private_subdir(&run_dir_fd, c"staged")
            .map_err(|err| {
                write_err(format!(
                    "failed to create orphan recovery staging directory '{}': {err}",
                    run_dir.join("staged").display()
                ))
            })?;

        if let Some(bytes) = orig_index_bytes
            && let Err(err) =
                orphan_unix::write_private_file_in_dir(run_dir_fd.as_raw_fd(), c"index.orig", bytes)
        {
            return Err(write_err(format!(
                "failed to persist original index snapshot: {err}"
            )));
        }

        let root_fd = crate::utils::beneath::open_root(workdir).map_err(|err| {
            SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to open working tree root '{}': {err}",
                    workdir.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;

        let mut manifest_bytes = orphan_manifest_header_bytes(
            previous_branch,
            previous_commit,
            orig_index_bytes.is_some(),
        );
        let mut blob_bytes: u64 = 0;
        let mut total_bytes: u64 = manifest_bytes;
        let initial_cap = delete_targets.len().min(1024);
        let mut entries = Vec::with_capacity(initial_cap);
        let mut identities = Vec::with_capacity(initial_cap);

        for (idx, rel_path) in delete_targets.iter().enumerate() {
            let (parents, leaf) = parse_orphan_tracked_path(rel_path)?;
            let parent_fd = match orphan_unix::lookup_pinned_parent_dir(&root_fd, &parents) {
                Ok(orphan_unix::PinnedParentLookup::Found { parent_fd, .. }) => parent_fd,
                Ok(orphan_unix::PinnedParentLookup::Missing) => {
                    let meta_cost =
                        orphan_entry_manifest_bytes_missing(rel_path, entries.is_empty());
                    charge_entry_manifest(&mut manifest_bytes, &mut total_bytes, meta_cost)?;
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::Missing,
                    });
                    identities.push(OrphanUnixIdentity::Missing);
                    continue;
                }
                Ok(orphan_unix::PinnedParentLookup::SymlinkAncestor(ancestor)) => {
                    return Err(symlink_ancestor_blocked_error(&ancestor, rel_path));
                }
                Err(err) => {
                    return Err(write_err(format!(
                        "failed to inspect ancestors of '{rel_path}' for recovery: {err}"
                    )));
                }
            };
            let c_leaf = orphan_unix::to_cstr(&leaf)
                .map_err(|err| blocked_err(format!("invalid path '{rel_path}': {err}")))?;

            let st = match orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
                Ok(st) => st,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    let meta_cost =
                        orphan_entry_manifest_bytes_missing(rel_path, entries.is_empty());
                    charge_entry_manifest(&mut manifest_bytes, &mut total_bytes, meta_cost)?;
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::Missing,
                    });
                    identities.push(OrphanUnixIdentity::Missing);
                    continue;
                }
                Err(err) => {
                    return Err(write_err(format!(
                        "failed to inspect '{rel_path}' for recovery snapshot: {err}"
                    )));
                }
            };
            let st_id = orphan_unix::stat_identity(&st);

            match st.st_mode & libc::S_IFMT {
                libc::S_IFLNK => {
                    let target_bytes =
                        orphan_unix::readlinkat_bytes(parent_fd.as_raw_fd(), &c_leaf).map_err(
                            |err| {
                                write_err(format!(
                                    "failed to read symlink '{rel_path}' for recovery: {err}"
                                ))
                            },
                        )?;
                    if target_bytes.contains(&0) {
                        return Err(blocked_err(format!(
                            "refusing to capture symlink '{rel_path}' whose target contains a NUL byte"
                        )));
                    }
                    let st_after = orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf)
                        .map_err(|err| {
                            blocked_err(format!(
                                "tracked worktree symlink '{rel_path}' changed concurrently during orphan recovery snapshot: {err}"
                            ))
                        })?;
                    if (st_after.st_mode & libc::S_IFMT) != libc::S_IFLNK
                        || orphan_unix::stat_identity(&st_after) != st_id
                    {
                        return Err(blocked_err(format!(
                            "tracked worktree symlink '{rel_path}' was replaced concurrently during orphan recovery snapshot"
                        )));
                    }
                    let meta_cost = orphan_entry_manifest_bytes_symlink(
                        rel_path,
                        &target_bytes,
                        entries.is_empty(),
                    );
                    charge_entry_manifest(&mut manifest_bytes, &mut total_bytes, meta_cost)?;
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::Symlink { target_bytes },
                    });
                    identities.push(OrphanUnixIdentity::Symlink(st_id));
                }
                libc::S_IFREG => {
                    let mut src_file = match orphan_unix::openat_reg_readonly_nohang(
                        parent_fd.as_raw_fd(),
                        &c_leaf,
                    ) {
                        Ok(file) => file,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {
                            let meta_cost =
                                orphan_entry_manifest_bytes_missing(rel_path, entries.is_empty());
                            charge_entry_manifest(
                                &mut manifest_bytes,
                                &mut total_bytes,
                                meta_cost,
                            )?;
                            entries.push(OrphanCapturedEntry {
                                path: rel_path.clone(),
                                kind: OrphanCapturedEntryKind::Missing,
                            });
                            identities.push(OrphanUnixIdentity::Missing);
                            continue;
                        }
                        Err(err)
                            if err.kind() == io::ErrorKind::InvalidInput
                                || err.raw_os_error() == Some(libc::ELOOP) =>
                        {
                            return Err(blocked_err(format!(
                                "refusing to capture non-regular worktree entry '{rel_path}' for orphan recovery: {err}"
                            )));
                        }
                        Err(err) => {
                            return Err(write_err(format!(
                                "failed to open '{rel_path}' for recovery snapshot: {err}"
                            )));
                        }
                    };
                    let st_before = orphan_unix::fstat_fd(src_file.as_raw_fd()).map_err(|err| {
                        write_err(format!(
                            "failed to stat opened '{rel_path}' for recovery snapshot: {err}"
                        ))
                    })?;
                    if (st_before.st_mode & libc::S_IFMT) != libc::S_IFREG {
                        return Err(blocked_err(format!(
                            "refusing to capture non-regular worktree entry '{rel_path}' for orphan recovery"
                        )));
                    }
                    let id_before = orphan_unix::stat_identity(&st_before);
                    if id_before != st_id {
                        return Err(blocked_err(format!(
                            "tracked worktree file '{rel_path}' was modified or replaced concurrently during orphan recovery snapshot"
                        )));
                    }
                    let meta = src_file.metadata().map_err(|err| {
                        write_err(format!(
                            "failed to stat opened '{rel_path}' for recovery snapshot: {err}"
                        ))
                    })?;
                    let mode = Some(meta.permissions().mode());
                    let file_len = u64::try_from(st_before.st_size).map_err(|_| {
                        write_err(format!(
                            "invalid file size for '{rel_path}' during orphan recovery snapshot"
                        ))
                    })?;
                    let blob_file = format!("{idx}.bin");
                    let meta_cost = orphan_entry_manifest_bytes_file(
                        rel_path,
                        &blob_file,
                        mode,
                        entries.is_empty(),
                    );
                    if meta_cost > max_manifest_bytes.saturating_sub(manifest_bytes) {
                        return Err(blocked_err(format!(
                            "orphan recovery manifest exceeded the {max_manifest_bytes}-byte limit"
                        )));
                    }
                    if meta_cost > max_bytes.saturating_sub(total_bytes) {
                        return Err(write_err(format!(
                            "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
                        )));
                    }
                    let remaining_for_blob = max_bytes
                        .saturating_sub(total_bytes)
                        .saturating_sub(meta_cost);
                    if file_len > remaining_for_blob {
                        return Err(write_err(format!(
                            "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
                        )));
                    }

                    let c_blob_file = CString::new(blob_file.as_str()).map_err(|err| {
                        write_err(format!("invalid recovery blob name '{blob_file}': {err}"))
                    })?;
                    let mut dst_file = orphan_unix::create_private_file_in_dir(
                        files_dir_fd.as_raw_fd(),
                        &c_blob_file,
                    )
                    .map_err(|err| {
                        write_err(format!(
                            "failed to create recovery file for '{rel_path}': {err}"
                        ))
                    })?;
                    let copied = orphan_unix::copy_bounded_to_private_file(
                        &mut src_file,
                        &mut dst_file,
                        remaining_for_blob,
                        max_bytes,
                    )
                    .map_err(|err| {
                        write_err(format!(
                            "failed to write recovery bytes for '{rel_path}': {err}"
                        ))
                    })?;
                    let st_after = orphan_unix::fstat_fd(src_file.as_raw_fd()).map_err(|err| {
                        write_err(format!(
                            "failed to re-stat '{rel_path}' after recovery snapshot copy: {err}"
                        ))
                    })?;
                    let st_leaf = orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf)
                        .map_err(|err| {
                            blocked_err(format!(
                                "tracked worktree file '{rel_path}' disappeared or changed concurrently during orphan recovery snapshot: {err}"
                            ))
                        })?;
                    if copied != file_len
                        || orphan_unix::stat_identity(&st_after) != id_before
                        || (st_leaf.st_mode & libc::S_IFMT) != libc::S_IFREG
                        || orphan_unix::stat_identity(&st_leaf) != id_before
                    {
                        return Err(blocked_err(format!(
                            "tracked worktree file '{rel_path}' was modified or replaced concurrently during orphan recovery snapshot"
                        )));
                    }
                    manifest_bytes = manifest_bytes.saturating_add(meta_cost);
                    blob_bytes = blob_bytes.saturating_add(copied);
                    total_bytes = manifest_bytes.saturating_add(blob_bytes);
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::File { blob_file, mode },
                    });
                    identities.push(OrphanUnixIdentity::File(id_before));
                }
                _ => {
                    return Err(blocked_err(format!(
                        "refusing to capture non-regular worktree entry '{rel_path}' for orphan recovery"
                    )));
                }
            }
        }

        let manifest_ref = OrphanRecoveryManifestRef {
            previous_branch,
            previous_commit,
            index_existed: orig_index_bytes.is_some(),
            entries: &entries,
        };
        let writer_limit = max_manifest_bytes.min(max_bytes.saturating_sub(blob_bytes));
        orphan_unix::write_private_json_atomic_bounded_in_dir(
            run_dir_fd.as_raw_fd(),
            c"manifest.json",
            c"manifest.json.tmp",
            &manifest_ref,
            writer_limit,
        )
        .map_err(|err| write_err(format!("failed to write orphan recovery manifest: {err}")))?;
        if crate::utils::atomic_write::sync_data_enabled() {
            let _ = run_dir_fd.sync_all();
        }
        Ok(PopulatedOrphanRecovery {
            entries,
            identities,
            staged_dir_fd,
        })
    }

    #[cfg(not(unix))]
    {
        use std::{
            fs,
            io::{Read, Write},
        };

        let _ = (base_dir, run_id);
        let files_dir = run_dir.join("files");
        fs::create_dir_all(&files_dir).map_err(|err| {
            write_err(format!(
                "failed to create orphan recovery directory '{}': {err}",
                files_dir.display()
            ))
        })?;
        *created_run_dir = true;

        if let Some(bytes) = orig_index_bytes {
            let orig_idx_path = run_dir.join("index.orig");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&orig_idx_path)
                .map_err(|err| {
                    write_err(format!("failed to persist original index snapshot: {err}"))
                })?;
            file.write_all(bytes)
                .and_then(|()| file.flush())
                .and_then(|()| {
                    if crate::utils::atomic_write::sync_data_enabled() {
                        file.sync_data()
                    } else {
                        Ok(())
                    }
                })
                .map_err(|err| {
                    write_err(format!("failed to persist original index snapshot: {err}"))
                })?;
        }

        let mut manifest_bytes = orphan_manifest_header_bytes(
            previous_branch,
            previous_commit,
            orig_index_bytes.is_some(),
        );
        let mut blob_bytes: u64 = 0;
        let mut total_bytes: u64 = manifest_bytes;
        let mut entries = Vec::with_capacity(delete_targets.len().min(1024));

        for (idx, rel_path) in delete_targets.iter().enumerate() {
            check_no_symlink_ancestor(workdir, rel_path)?;
            let abs = workdir.join(rel_path);
            match fs::symlink_metadata(&abs) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    let meta_cost =
                        orphan_entry_manifest_bytes_missing(rel_path, entries.is_empty());
                    charge_entry_manifest(&mut manifest_bytes, &mut total_bytes, meta_cost)?;
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::Missing,
                    });
                }
                Err(err) => {
                    return Err(write_err(format!(
                        "failed to inspect '{rel_path}' for recovery snapshot: {err}"
                    )));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    let link_target = fs::read_link(&abs).map_err(|err| {
                        write_err(format!(
                            "failed to read symlink '{rel_path}' for recovery: {err}"
                        ))
                    })?;
                    #[cfg(windows)]
                    let (meta_cost, kind) = {
                        use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
                        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                        let target_wide: Vec<u16> = link_target.as_os_str().encode_wide().collect();
                        let is_dir = (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0;
                        let cost = orphan_entry_manifest_bytes_symlink(
                            rel_path,
                            &target_wide,
                            is_dir,
                            entries.is_empty(),
                        );
                        (
                            cost,
                            OrphanCapturedEntryKind::Symlink {
                                target_wide,
                                is_dir,
                            },
                        )
                    };
                    #[cfg(not(windows))]
                    let (meta_cost, kind) = {
                        let target_bytes = link_target.into_os_string().into_encoded_bytes();
                        let cost = orphan_entry_manifest_bytes_symlink(
                            rel_path,
                            &target_bytes,
                            entries.is_empty(),
                        );
                        (cost, OrphanCapturedEntryKind::Symlink { target_bytes })
                    };
                    charge_entry_manifest(&mut manifest_bytes, &mut total_bytes, meta_cost)?;
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind,
                    });
                }
                Ok(meta) if meta.file_type().is_file() => {
                    let blob_file = format!("{idx}.bin");
                    let meta_cost = orphan_entry_manifest_bytes_file(
                        rel_path,
                        &blob_file,
                        None,
                        entries.is_empty(),
                    );
                    if meta_cost > max_manifest_bytes.saturating_sub(manifest_bytes) {
                        return Err(blocked_err(format!(
                            "orphan recovery manifest exceeded the {max_manifest_bytes}-byte limit"
                        )));
                    }
                    if meta_cost > max_bytes.saturating_sub(total_bytes) {
                        return Err(write_err(format!(
                            "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
                        )));
                    }
                    let remaining_for_blob = max_bytes
                        .saturating_sub(total_bytes)
                        .saturating_sub(meta_cost);
                    if meta.len() > remaining_for_blob {
                        return Err(write_err(format!(
                            "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
                        )));
                    }
                    let mut src = fs::File::open(&abs).map_err(|err| {
                        write_err(format!(
                            "failed to open '{rel_path}' for recovery snapshot: {err}"
                        ))
                    })?;
                    let dest = files_dir.join(&blob_file);
                    let mut dst = fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&dest)
                        .map_err(|err| {
                            write_err(format!(
                                "failed to create recovery file for '{rel_path}': {err}"
                            ))
                        })?;
                    let mut limited = (&mut src).take(remaining_for_blob.saturating_add(1));
                    let mut buf = [0u8; 64 * 1024];
                    let mut copied: u64 = 0;
                    loop {
                        let n = limited.read(&mut buf).map_err(|err| {
                            write_err(format!(
                                "failed to read '{rel_path}' for recovery snapshot: {err}"
                            ))
                        })?;
                        if n == 0 {
                            break;
                        }
                        copied = copied.saturating_add(n as u64);
                        if copied > remaining_for_blob {
                            return Err(write_err(format!(
                                "orphan recovery snapshot exceeded the {max_bytes}-byte limit"
                            )));
                        }
                        dst.write_all(&buf[..n]).map_err(|err| {
                            write_err(format!(
                                "failed to write recovery bytes for '{rel_path}': {err}"
                            ))
                        })?;
                    }
                    dst.flush()
                        .and_then(|()| {
                            if crate::utils::atomic_write::sync_data_enabled() {
                                dst.sync_data()
                            } else {
                                Ok(())
                            }
                        })
                        .map_err(|err| {
                            write_err(format!(
                                "failed to sync recovery bytes for '{rel_path}': {err}"
                            ))
                        })?;
                    manifest_bytes = manifest_bytes.saturating_add(meta_cost);
                    blob_bytes = blob_bytes.saturating_add(copied);
                    total_bytes = manifest_bytes.saturating_add(blob_bytes);
                    entries.push(OrphanCapturedEntry {
                        path: rel_path.clone(),
                        kind: OrphanCapturedEntryKind::File {
                            blob_file,
                            mode: None,
                        },
                    });
                }
                Ok(_) => {
                    return Err(blocked_err(format!(
                        "refusing to capture non-regular worktree entry '{rel_path}' for orphan recovery"
                    )));
                }
            }
        }

        let manifest_ref = OrphanRecoveryManifestRef {
            previous_branch,
            previous_commit,
            index_existed: orig_index_bytes.is_some(),
            entries: &entries,
        };
        let writer_limit = max_manifest_bytes.min(max_bytes.saturating_sub(blob_bytes));
        let tmp_manifest = run_dir.join("manifest.json.tmp");
        let manifest_path = run_dir.join("manifest.json");
        let manifest_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_manifest)
            .map_err(|err| write_err(format!("failed to write orphan recovery manifest: {err}")))?;
        let mut writer =
            BoundedCountingWriter::new(io::BufWriter::new(manifest_file), writer_limit);
        if let Err(err) = serde_json::to_writer(&mut writer, &manifest_ref) {
            drop(writer);
            let _ = fs::remove_file(&tmp_manifest);
            return Err(write_err(format!(
                "failed to serialize orphan recovery manifest: {err}"
            )));
        }
        if let Err(err) = writer.flush() {
            drop(writer);
            let _ = fs::remove_file(&tmp_manifest);
            return Err(write_err(format!(
                "failed to write orphan recovery manifest: {err}"
            )));
        }
        let manifest_file = match writer.into_inner().into_inner() {
            Ok(file) => file,
            Err(err) => {
                let _ = fs::remove_file(&tmp_manifest);
                return Err(write_err(format!(
                    "failed to flush orphan recovery manifest: {}",
                    err.into_error()
                )));
            }
        };
        if crate::utils::atomic_write::sync_data_enabled()
            && let Err(err) = manifest_file.sync_data()
        {
            drop(manifest_file);
            let _ = fs::remove_file(&tmp_manifest);
            return Err(write_err(format!(
                "failed to sync orphan recovery manifest: {err}"
            )));
        }
        drop(manifest_file);
        if let Err(err) = fs::rename(&tmp_manifest, &manifest_path) {
            let _ = fs::remove_file(&tmp_manifest);
            return Err(write_err(format!(
                "failed to publish orphan recovery manifest: {err}"
            )));
        }
        let _ = sync_parent_dir_if_enabled(&manifest_path);
        Ok(PopulatedOrphanRecovery { entries })
    }
}

fn restore_worktree_from_recovery_record(
    workdir: &std::path::Path,
    record: &OrphanRecoveryRecord,
    indices_to_restore: &[usize],
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::{ffi::CString, os::fd::AsRawFd, path::Path};

        let root_fd = crate::utils::beneath::open_root(workdir)
            .map_err(|err| format!("failed to open workdir root for rollback: {err}"))?;
        let record_dir_fd = crate::utils::beneath::open_root(&record.dir)
            .map_err(|err| format!("failed to open recovery dir for rollback: {err}"))?;
        let files_dir_fd = crate::utils::beneath::open_beneath(&record_dir_fd, Path::new("files"))
            .map_err(|err| format!("failed to open recovery files dir for rollback: {err}"))?;

        let mut restore_errors: Vec<String> = Vec::new();
        for &idx in indices_to_restore.iter().rev() {
            let Some(entry) = record.entries.get(idx) else {
                continue;
            };
            if matches!(entry.kind, OrphanCapturedEntryKind::Missing) {
                continue;
            }
            let (parents, leaf) = match parse_orphan_tracked_path(&entry.path) {
                Ok(parsed) => parsed,
                Err(err) => {
                    restore_errors.push(format!("unsafe recovery path '{}': {err}", entry.path));
                    continue;
                }
            };
            let parent_fd = match orphan_unix::ensure_pinned_parent_dir_for_restore(
                &root_fd,
                &parents,
                &entry.path,
            ) {
                Ok(fd) => fd,
                Err(err) => {
                    restore_errors.push(err);
                    continue;
                }
            };
            let c_leaf = match orphan_unix::to_cstr(&leaf) {
                Ok(c) => c,
                Err(err) => {
                    restore_errors.push(format!("invalid leaf name for '{}': {err}", entry.path));
                    continue;
                }
            };
            if let (Some(staged_fd), Some(Some(staged_name))) =
                (record.staged_dir_fd.as_ref(), record.staged_names.get(idx))
            {
                let c_staged = match CString::new(staged_name.as_str()) {
                    Ok(c) => c,
                    Err(err) => {
                        restore_errors
                            .push(format!("invalid staged name for '{}': {err}", entry.path));
                        continue;
                    }
                };
                if let Err(err) = orphan_unix::renameat_noreplace(
                    staged_fd.as_raw_fd(),
                    &c_staged,
                    parent_fd.as_raw_fd(),
                    &c_leaf,
                ) {
                    restore_errors.push(format!("failed to restore '{}': {err}", entry.path));
                }
                continue;
            }

            match &entry.kind {
                OrphanCapturedEntryKind::Missing => {}
                OrphanCapturedEntryKind::File { blob_file, mode } => {
                    let c_blob = match CString::new(blob_file.as_str()) {
                        Ok(c) => c,
                        Err(err) => {
                            restore_errors.push(format!(
                                "invalid recovery blob name for '{}': {err}",
                                entry.path
                            ));
                            continue;
                        }
                    };
                    let mut src = match orphan_unix::openat_reg_readonly_nohang(
                        files_dir_fd.as_raw_fd(),
                        &c_blob,
                    ) {
                        Ok(file) => file,
                        Err(err) => {
                            restore_errors.push(format!(
                                "failed to open recovery blob for '{}': {err}",
                                entry.path
                            ));
                            continue;
                        }
                    };
                    if let Err(err) = orphan_unix::atomic_restore_regular_file_in_dir(
                        parent_fd.as_raw_fd(),
                        &c_leaf,
                        &mut src,
                        *mode,
                        None,
                    ) {
                        restore_errors.push(format!("failed to restore '{}': {err}", entry.path));
                    }
                }
                OrphanCapturedEntryKind::Symlink { target_bytes } => {
                    let c_target = match CString::new(target_bytes.as_slice()) {
                        Ok(c) => c,
                        Err(err) => {
                            restore_errors.push(format!(
                                "invalid symlink target for '{}': {err}",
                                entry.path
                            ));
                            continue;
                        }
                    };
                    if let Err(err) = orphan_unix::restore_symlink_noreplace_in_dir(
                        parent_fd.as_raw_fd(),
                        &c_leaf,
                        &c_target,
                    ) {
                        restore_errors
                            .push(format!("failed to restore symlink '{}': {err}", entry.path));
                    }
                }
            }
        }
        if !restore_errors.is_empty() {
            return Err(restore_errors.join("; "));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        use std::{fs, io::Write};

        let files_dir = record.dir.join("files");
        let mut restore_errors: Vec<String> = Vec::new();
        for &idx in indices_to_restore.iter().rev() {
            let Some(entry) = record.entries.get(idx) else {
                continue;
            };
            let abs = workdir.join(&entry.path);
            match &entry.kind {
                OrphanCapturedEntryKind::Missing => {}
                OrphanCapturedEntryKind::File { blob_file, mode } => {
                    let _ = mode;
                    if let Some(parent) = abs.parent()
                        && let Err(err) = fs::create_dir_all(parent)
                    {
                        restore_errors.push(format!(
                            "failed to recreate parent dir for '{}': {err}",
                            entry.path
                        ));
                        continue;
                    }
                    let bytes = match fs::read(files_dir.join(blob_file)) {
                        Ok(b) => b,
                        Err(err) => {
                            restore_errors.push(format!(
                                "failed to read recovery blob for '{}': {err}",
                                entry.path
                            ));
                            continue;
                        }
                    };
                    match fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&abs)
                    {
                        Ok(mut file) => {
                            if let Err(err) = file.write_all(&bytes).and_then(|()| file.flush()) {
                                restore_errors
                                    .push(format!("failed to restore '{}': {err}", entry.path));
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                            restore_errors.push(format!(
                                "failed to restore '{}': refusing to overwrite concurrently created worktree entry during rollback",
                                entry.path
                            ));
                        }
                        Err(err) => {
                            restore_errors
                                .push(format!("failed to restore '{}': {err}", entry.path));
                        }
                    }
                }
                #[cfg(windows)]
                OrphanCapturedEntryKind::Symlink {
                    target_wide,
                    is_dir,
                } => {
                    use std::os::windows::ffi::OsStringExt;

                    if let Some(parent) = abs.parent()
                        && let Err(err) = fs::create_dir_all(parent)
                    {
                        restore_errors.push(format!(
                            "failed to recreate parent dir for '{}': {err}",
                            entry.path
                        ));
                        continue;
                    }
                    let target = std::ffi::OsString::from_wide(target_wide);
                    let res = if *is_dir {
                        std::os::windows::fs::symlink_dir(&target, &abs)
                    } else {
                        std::os::windows::fs::symlink_file(&target, &abs)
                    };
                    match res {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                            restore_errors.push(format!(
                                "failed to restore symlink '{}': refusing to overwrite concurrently created worktree entry during rollback",
                                entry.path
                            ));
                        }
                        Err(err) => {
                            restore_errors
                                .push(format!("failed to restore symlink '{}': {err}", entry.path));
                        }
                    }
                }
                #[cfg(not(windows))]
                OrphanCapturedEntryKind::Symlink { target_bytes } => {
                    let _ = target_bytes;
                    restore_errors.push(format!(
                        "failed to restore symlink '{}': symlink rollback is unsupported on this platform",
                        entry.path
                    ));
                }
            }
        }
        if !restore_errors.is_empty() {
            return Err(restore_errors.join("; "));
        }
        Ok(())
    }
}

#[cfg(not(unix))]
fn prune_empty_parent_dirs(workdir: &std::path::Path, file_abs: &std::path::Path) {
    let mut cur = file_abs.parent();
    while let Some(dir) = cur {
        if dir == workdir || !dir.starts_with(workdir) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

enum CleanStagedKind {
    Renamed {
        staged_name: String,
    },
    CopiedFile {
        staged_name: String,
        modified: Option<std::time::SystemTime>,
        #[cfg(unix)]
        mode: Option<u32>,
    },
    Symlink {
        #[cfg(unix)]
        target_bytes: Vec<u8>,
        #[cfg(not(unix))]
        target: std::path::PathBuf,
        #[cfg(windows)]
        is_dir: bool,
    },
}

#[cfg(unix)]
fn verify_unix_entry_matches_expected(
    dir_fd: std::os::fd::RawFd,
    leaf: &std::ffi::CStr,
    rel_path: &str,
    expected: &OrphanUnixExpected,
) -> Result<bool, OrphanStageError> {
    use std::io;

    let st = match orphan_unix::fstatat_nofollow(dir_fd, leaf) {
        Ok(st) => st,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(OrphanStageError::Io(err)),
    };
    let cur_id = orphan_unix::stat_identity(&st);
    match expected {
        OrphanUnixExpected::Missing => Err(OrphanStageError::Blocked(format!(
            "refusing to remove tracked path '{rel_path}': entry was concurrently created after orphan snapshot"
        ))),
        OrphanUnixExpected::File(exp_stat) => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG || cur_id != *exp_stat {
                return Err(OrphanStageError::Blocked(format!(
                    "refusing to remove tracked file '{rel_path}': file was modified or replaced concurrently after orphan snapshot"
                )));
            }
            Ok(true)
        }
        OrphanUnixExpected::Symlink {
            stat: exp_stat,
            target_bytes,
        } => {
            if (st.st_mode & libc::S_IFMT) != libc::S_IFLNK || cur_id != *exp_stat {
                return Err(OrphanStageError::Blocked(format!(
                    "refusing to remove tracked symlink '{rel_path}': symlink was modified or replaced concurrently after orphan snapshot"
                )));
            }
            let cur_target =
                orphan_unix::readlinkat_bytes(dir_fd, leaf).map_err(OrphanStageError::Io)?;
            if cur_target != *target_bytes {
                return Err(OrphanStageError::Blocked(format!(
                    "refusing to remove tracked symlink '{rel_path}': symlink target changed concurrently after orphan snapshot"
                )));
            }
            Ok(true)
        }
    }
}

#[cfg(unix)]
fn verify_moved_entry_or_put_back(
    parent_fd: std::os::fd::RawFd,
    leaf: &std::ffi::CStr,
    staged_fd: std::os::fd::RawFd,
    c_staged: &std::ffi::CStr,
    rel_path: &str,
    expected: &OrphanUnixExpected,
) -> Result<(), OrphanStageError> {
    match verify_unix_entry_matches_expected(staged_fd, c_staged, rel_path, expected) {
        Ok(true) => Ok(()),
        Ok(false) | Err(OrphanStageError::Blocked(_)) => {
            match orphan_unix::renameat_noreplace(staged_fd, c_staged, parent_fd, leaf) {
                Ok(()) => Err(OrphanStageError::Blocked(format!(
                    "refusing to remove tracked entry '{rel_path}': entry was modified or replaced concurrently"
                ))),
                Err(put_back_err) => Err(OrphanStageError::BlockedPreserveArtifacts(format!(
                    "refusing to remove tracked entry '{rel_path}': entry was modified or replaced concurrently and restoring the displaced entry failed ({put_back_err}); displaced entry remains preserved as '{}'",
                    c_staged.to_string_lossy()
                ))),
            }
        }
        Err(err) => match orphan_unix::renameat_noreplace(staged_fd, c_staged, parent_fd, leaf) {
            Ok(()) => Err(err),
            Err(put_back_err) => {
                let err_msg = match err {
                    OrphanStageError::Blocked(m)
                    | OrphanStageError::BlockedPreserveArtifacts(m) => m,
                    OrphanStageError::Io(io_err) => io_err.to_string(),
                };
                Err(OrphanStageError::BlockedPreserveArtifacts(format!(
                    "failed to verify moved entry '{rel_path}' ({err_msg}) and restoring the displaced entry failed ({put_back_err}); displaced entry remains preserved as '{}'",
                    c_staged.to_string_lossy()
                )))
            }
        },
    }
}

#[cfg(unix)]
fn capture_clean_orphan_identities(
    workdir: &std::path::Path,
    delete_targets: &[String],
) -> Result<Vec<OrphanUnixExpected>, SwitchError> {
    use std::{io, os::fd::AsRawFd};

    let read_err = |msg: String| -> SwitchError {
        SwitchError::DelegatedCli(
            CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed),
        )
    };
    let blocked_err = |msg: String| -> SwitchError {
        SwitchError::DelegatedCli(
            CliError::fatal(msg).with_stable_code(StableErrorCode::ConflictOperationBlocked),
        )
    };

    let root_fd = crate::utils::beneath::open_root(workdir).map_err(|err| {
        read_err(format!(
            "failed to open working tree root '{}': {err}",
            workdir.display()
        ))
    })?;

    let mut identities = Vec::with_capacity(delete_targets.len());
    for rel_path in delete_targets {
        let (parents, leaf) = parse_orphan_tracked_path(rel_path)?;
        let parent_fd = match orphan_unix::lookup_pinned_parent_dir(&root_fd, &parents) {
            Ok(orphan_unix::PinnedParentLookup::Found { parent_fd, .. }) => parent_fd,
            Ok(orphan_unix::PinnedParentLookup::Missing) => {
                identities.push(OrphanUnixExpected::Missing);
                continue;
            }
            Ok(orphan_unix::PinnedParentLookup::SymlinkAncestor(ancestor)) => {
                return Err(symlink_ancestor_blocked_error(&ancestor, rel_path));
            }
            Err(err) => {
                return Err(read_err(format!(
                    "failed to inspect ancestors of '{rel_path}' before staging: {err}"
                )));
            }
        };
        let c_leaf = orphan_unix::to_cstr(&leaf)
            .map_err(|err| blocked_err(format!("invalid path '{rel_path}': {err}")))?;
        let st = match orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf) {
            Ok(st) => st,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                identities.push(OrphanUnixExpected::Missing);
                continue;
            }
            Err(err) => {
                return Err(read_err(format!(
                    "failed to inspect '{rel_path}' before staging: {err}"
                )));
            }
        };
        let st_id = orphan_unix::stat_identity(&st);
        match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => identities.push(OrphanUnixExpected::File(st_id)),
            libc::S_IFLNK => {
                let target_bytes = orphan_unix::readlinkat_bytes(parent_fd.as_raw_fd(), &c_leaf)
                    .map_err(|err| {
                        read_err(format!(
                            "failed to read symlink '{rel_path}' before staging: {err}"
                        ))
                    })?;
                if target_bytes.contains(&0) {
                    return Err(blocked_err(format!(
                        "refusing to stage symlink '{rel_path}' whose target contains a NUL byte"
                    )));
                }
                let st_after = orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), &c_leaf)
                    .map_err(|err| {
                        blocked_err(format!(
                            "tracked symlink '{rel_path}' changed concurrently before staging: {err}"
                        ))
                    })?;
                if (st_after.st_mode & libc::S_IFMT) != libc::S_IFLNK
                    || orphan_unix::stat_identity(&st_after) != st_id
                {
                    return Err(blocked_err(format!(
                        "tracked symlink '{rel_path}' was replaced concurrently before staging"
                    )));
                }
                identities.push(OrphanUnixExpected::Symlink {
                    stat: st_id,
                    target_bytes,
                });
            }
            _ => {
                return Err(blocked_err(format!(
                    "refusing to stage non-regular worktree entry '{rel_path}'"
                )));
            }
        }
    }
    Ok(identities)
}

#[cfg(unix)]
fn quarantine_verified_entry_in_dir(
    parent_fd: std::os::fd::RawFd,
    leaf: &std::ffi::CStr,
    rel_path: &str,
    expected: &OrphanUnixExpected,
) -> Result<Option<std::ffi::CString>, OrphanStageError> {
    use std::{ffi::CString, io, sync::atomic::Ordering};

    let pid = std::process::id();
    for _ in 0..64 {
        let seq = ORPHAN_ARTIFACT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let qname = format!(".libra-orphan-rm-{pid}-{seq}");
        let c_quarantine = CString::new(qname.as_str()).map_err(|err| {
            OrphanStageError::Io(io::Error::new(io::ErrorKind::InvalidInput, err))
        })?;
        match orphan_unix::renameat_noreplace(parent_fd, leaf, parent_fd, &c_quarantine) {
            Ok(()) => {
                verify_moved_entry_or_put_back(
                    parent_fd,
                    leaf,
                    parent_fd,
                    &c_quarantine,
                    rel_path,
                    expected,
                )?;
                return Ok(Some(c_quarantine));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(OrphanStageError::Io(err)),
        }
    }
    Err(OrphanStageError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("failed to allocate unique same-directory quarantine name for '{rel_path}'"),
    )))
}

#[cfg(unix)]
fn put_back_quarantined_entry(
    parent_fd: std::os::fd::RawFd,
    leaf: &std::ffi::CStr,
    c_quarantine: &std::ffi::CStr,
    rel_path: &str,
    cause: OrphanStageError,
) -> OrphanStageError {
    match orphan_unix::renameat_noreplace(parent_fd, c_quarantine, parent_fd, leaf) {
        Ok(()) => cause,
        Err(put_back_err) => {
            let cause_msg = match cause {
                OrphanStageError::Blocked(m) | OrphanStageError::BlockedPreserveArtifacts(m) => m,
                OrphanStageError::Io(e) => e.to_string(),
            };
            OrphanStageError::BlockedPreserveArtifacts(format!(
                "{cause_msg}; additionally failed to restore quarantined entry '{rel_path}' ({put_back_err}); displaced entry remains preserved alongside '{rel_path}' as '{}'",
                c_quarantine.to_string_lossy()
            ))
        }
    }
}

#[cfg(unix)]
fn remove_entry_matching_recovery_snapshot(
    idx: usize,
    rel_path: &str,
    parent_fd: &std::fs::File,
    c_leaf: &std::ffi::CStr,
    record: &mut OrphanRecoveryRecord,
) -> Result<bool, OrphanStageError> {
    use std::{ffi::CString, io, os::fd::AsRawFd};

    let expected = match (record.identities.get(idx), record.entries.get(idx)) {
        (Some(OrphanUnixIdentity::Missing), _) => OrphanUnixExpected::Missing,
        (Some(OrphanUnixIdentity::File(stat)), _) => OrphanUnixExpected::File(*stat),
        (
            Some(OrphanUnixIdentity::Symlink(stat)),
            Some(OrphanCapturedEntry {
                kind: OrphanCapturedEntryKind::Symlink { target_bytes },
                ..
            }),
        ) => OrphanUnixExpected::Symlink {
            stat: *stat,
            target_bytes: target_bytes.clone(),
        },
        _ => {
            return Err(OrphanStageError::Blocked(format!(
                "missing recovery snapshot identity for tracked path '{rel_path}'"
            )));
        }
    };

    if !verify_unix_entry_matches_expected(parent_fd.as_raw_fd(), c_leaf, rel_path, &expected)? {
        return Ok(false);
    }

    if let Some(ref staged_fd) = record.staged_dir_fd {
        let staged_name = format!("{idx:08}.entry");
        let c_staged = CString::new(staged_name.as_str()).map_err(|err| {
            OrphanStageError::Io(io::Error::new(io::ErrorKind::InvalidInput, err))
        })?;
        // SAFETY: both `parent_fd` and `staged_fd` are pinned directory fds and
        // `c_leaf` / `c_staged` are single-component names. `renameat` never follows symlinks.
        let rc = unsafe {
            libc::renameat(
                parent_fd.as_raw_fd(),
                c_leaf.as_ptr(),
                staged_fd.as_raw_fd(),
                c_staged.as_ptr(),
            )
        };
        if rc == 0 {
            verify_moved_entry_or_put_back(
                parent_fd.as_raw_fd(),
                c_leaf,
                staged_fd.as_raw_fd(),
                &c_staged,
                rel_path,
                &expected,
            )?;
            if let Some(slot) = record.staged_names.get_mut(idx) {
                *slot = Some(staged_name);
            }
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        if !is_cross_device_link(&err) {
            return Err(OrphanStageError::Io(err));
        }
    }

    // Cross-device (or unstaged) fallback: atomically rename `c_leaf` to a
    // unique hidden name in the SAME directory (never EXDEV), verify the moved
    // entry still matches the captured identity (putting any concurrently
    // swapped replacement back without clobbering), and only then unlink the
    // quarantined entry.
    let Some(c_quarantine) =
        quarantine_verified_entry_in_dir(parent_fd.as_raw_fd(), c_leaf, rel_path, &expected)?
    else {
        return Ok(false);
    };

    // SAFETY: `parent_fd` is a pinned no-follow directory fd and `c_quarantine`
    // is a unique single-component entry already verified against `expected`.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_quarantine.as_ptr(), 0) };
    if rc == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            Ok(true)
        } else {
            Err(put_back_quarantined_entry(
                parent_fd.as_raw_fd(),
                c_leaf,
                &c_quarantine,
                rel_path,
                OrphanStageError::Io(err),
            ))
        }
    }
}

/// Lossless same-filesystem staging dir for non-force `switch --orphan`
/// rollback. Moving clean files here with `renameat`/`fs::rename` is O(1)
/// zero-copy, imposes no size cap, and preserves materialized LFS payloads,
/// CRLF bytes, symlinks, modes, and mtimes byte-for-byte. On cross-device
/// (`EXDEV`) layouts, regular files preserve their mode and modification time
/// and symlinks record their raw link target without ever following the link.
struct CleanOrphanRollbackStaging {
    dir: std::path::PathBuf,
    #[cfg(unix)]
    dir_fd: Option<std::fs::File>,
    #[cfg(unix)]
    expected_identities: Option<Vec<OrphanUnixExpected>>,
    moved: Vec<(String, CleanStagedKind)>,
}

impl CleanOrphanRollbackStaging {
    fn create(storage_dir: &std::path::Path) -> Result<Self, SwitchError> {
        use std::sync::atomic::Ordering;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = ORPHAN_ARTIFACT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base_dir = storage_dir.join("switch-orphan-staging");
        let run_name = format!("{}-{nanos}-{seq}", std::process::id());
        let dir = base_dir.join(&run_name);

        #[cfg(unix)]
        {
            let base_fd = orphan_unix::ensure_private_dir(&base_dir).map_err(|err| {
                SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to create orphan rollback staging base dir '{}': {err}",
                        base_dir.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
                )
            })?;
            let c_run_name = std::ffi::CString::new(run_name.as_str()).map_err(|err| {
                SwitchError::DelegatedCli(
                    CliError::fatal(format!("invalid staging dir name '{run_name}': {err}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                )
            })?;
            let dir_fd =
                orphan_unix::create_new_private_subdir(&base_fd, &c_run_name).map_err(|err| {
                    SwitchError::DelegatedCli(
                        CliError::fatal(format!(
                            "failed to create orphan rollback staging dir '{}': {err}",
                            dir.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                    )
                })?;
            Ok(Self {
                dir,
                dir_fd: Some(dir_fd),
                expected_identities: None,
                moved: Vec::new(),
            })
        }

        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(&dir).map_err(|err| {
                SwitchError::DelegatedCli(
                    CliError::fatal(format!(
                        "failed to create orphan rollback staging dir '{}': {err}",
                        dir.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
                )
            })?;
            Ok(Self {
                dir,
                moved: Vec::new(),
            })
        }
    }

    fn create_for_targets(
        storage_dir: &std::path::Path,
        workdir: &std::path::Path,
        delete_targets: &[String],
    ) -> Result<Self, SwitchError> {
        #[cfg(unix)]
        {
            let identities = capture_clean_orphan_identities(workdir, delete_targets)?;
            let mut staging = Self::create(storage_dir)?;
            staging.expected_identities = Some(identities);
            Ok(staging)
        }
        #[cfg(not(unix))]
        {
            let _ = (workdir, delete_targets);
            Self::create(storage_dir)
        }
    }

    #[cfg(unix)]
    fn stage_remove_pinned(
        &mut self,
        idx: usize,
        rel_path: &str,
        parent_fd: &std::fs::File,
        leaf: &std::ffi::CStr,
    ) -> Result<bool, OrphanStageError> {
        use std::{
            ffi::CString,
            io::{self, Write},
            os::{fd::AsRawFd, unix::fs::PermissionsExt},
        };

        let staging_fd = self.dir_fd.as_ref().ok_or_else(|| {
            OrphanStageError::Io(io::Error::other(
                "orphan rollback staging directory already closed",
            ))
        })?;
        let staged_name = format!("{idx:08}.entry");
        let c_staged = CString::new(staged_name.as_str()).map_err(|err| {
            OrphanStageError::Io(io::Error::new(io::ErrorKind::InvalidInput, err))
        })?;

        let expected: OrphanUnixExpected = if let Some(ref identities) = self.expected_identities {
            let exp = identities.get(idx).ok_or_else(|| {
                OrphanStageError::Blocked(format!(
                    "missing captured identity for tracked path '{rel_path}'"
                ))
            })?;
            if !verify_unix_entry_matches_expected(parent_fd.as_raw_fd(), leaf, rel_path, exp)? {
                return Ok(false);
            }
            exp.clone()
        } else {
            let st = match orphan_unix::fstatat_nofollow(parent_fd.as_raw_fd(), leaf) {
                Ok(st) => st,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(OrphanStageError::Io(e)),
            };
            let st_id = orphan_unix::stat_identity(&st);
            match st.st_mode & libc::S_IFMT {
                libc::S_IFREG => OrphanUnixExpected::File(st_id),
                libc::S_IFLNK => {
                    let target_bytes = orphan_unix::readlinkat_bytes(parent_fd.as_raw_fd(), leaf)
                        .map_err(OrphanStageError::Io)?;
                    if target_bytes.contains(&0) {
                        return Err(OrphanStageError::Blocked(format!(
                            "refusing to stage symlink '{rel_path}' whose target contains a NUL byte"
                        )));
                    }
                    OrphanUnixExpected::Symlink {
                        stat: st_id,
                        target_bytes,
                    }
                }
                _ => {
                    return Err(OrphanStageError::Blocked(format!(
                        "refusing to stage non-regular worktree entry '{rel_path}'"
                    )));
                }
            }
        };

        // SAFETY: both `parent_fd` and `staging_fd` are pinned directory fds and
        // `leaf` / `c_staged` are single-component names. `renameat` never follows
        // symlinks at either leaf.
        let rc = unsafe {
            libc::renameat(
                parent_fd.as_raw_fd(),
                leaf.as_ptr(),
                staging_fd.as_raw_fd(),
                c_staged.as_ptr(),
            )
        };
        if rc == 0 {
            verify_moved_entry_or_put_back(
                parent_fd.as_raw_fd(),
                leaf,
                staging_fd.as_raw_fd(),
                &c_staged,
                rel_path,
                &expected,
            )?;
            self.moved.push((
                rel_path.to_string(),
                CleanStagedKind::Renamed { staged_name },
            ));
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(false);
        }
        if !is_cross_device_link(&err) {
            return Err(OrphanStageError::Io(err));
        }

        // Cross-device fallback (e.g. separate `.libra` mount): atomically
        // quarantine `leaf` inside the same directory (never EXDEV) and verify
        // its identity before copying/unlinking so a concurrent replacement
        // between check and unlink can never be deleted.
        let Some(c_quarantine) =
            quarantine_verified_entry_in_dir(parent_fd.as_raw_fd(), leaf, rel_path, &expected)?
        else {
            return Ok(false);
        };
        match expected {
            OrphanUnixExpected::Missing => {
                // `quarantine_verified_entry_in_dir` already returned `Blocked`
                // if anything existed at a `Missing` path.
                Ok(false)
            }
            OrphanUnixExpected::Symlink {
                stat: _,
                target_bytes: exp_target,
            } => {
                let target_bytes =
                    match orphan_unix::readlinkat_bytes(parent_fd.as_raw_fd(), &c_quarantine) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            return Err(put_back_quarantined_entry(
                                parent_fd.as_raw_fd(),
                                leaf,
                                &c_quarantine,
                                rel_path,
                                OrphanStageError::Io(e),
                            ));
                        }
                    };
                if target_bytes.contains(&0) || target_bytes != exp_target {
                    return Err(put_back_quarantined_entry(
                        parent_fd.as_raw_fd(),
                        leaf,
                        &c_quarantine,
                        rel_path,
                        OrphanStageError::Blocked(format!(
                            "refusing to stage tracked symlink '{rel_path}': symlink changed concurrently"
                        )),
                    ));
                }
                // SAFETY: `parent_fd` is a pinned directory fd and `c_quarantine`
                // is our unique verified same-dir quarantine entry.
                let unlink_rc =
                    unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_quarantine.as_ptr(), 0) };
                if unlink_rc != 0 {
                    let unlink_err = io::Error::last_os_error();
                    if unlink_err.kind() != io::ErrorKind::NotFound {
                        return Err(put_back_quarantined_entry(
                            parent_fd.as_raw_fd(),
                            leaf,
                            &c_quarantine,
                            rel_path,
                            OrphanStageError::Io(unlink_err),
                        ));
                    }
                }
                self.moved.push((
                    rel_path.to_string(),
                    CleanStagedKind::Symlink { target_bytes },
                ));
                Ok(true)
            }
            OrphanUnixExpected::File(exp_stat) => {
                let copy_result: Result<
                    (Option<std::time::SystemTime>, Option<u32>),
                    OrphanStageError,
                > = (|| {
                    let mut src = orphan_unix::openat_reg_readonly_nohang(
                        parent_fd.as_raw_fd(),
                        &c_quarantine,
                    )
                    .map_err(|e| {
                        if e.kind() == io::ErrorKind::InvalidInput
                            || e.raw_os_error() == Some(libc::ELOOP)
                        {
                            OrphanStageError::Blocked(format!(
                                "refusing to stage non-regular worktree entry '{rel_path}': {e}"
                            ))
                        } else {
                            OrphanStageError::Io(e)
                        }
                    })?;
                    let st_open =
                        orphan_unix::fstat_fd(src.as_raw_fd()).map_err(OrphanStageError::Io)?;
                    if (st_open.st_mode & libc::S_IFMT) != libc::S_IFREG
                        || orphan_unix::stat_identity(&st_open) != exp_stat
                    {
                        return Err(OrphanStageError::Blocked(format!(
                            "refusing to stage tracked file '{rel_path}': file was modified or replaced concurrently"
                        )));
                    }
                    let meta = src.metadata().map_err(OrphanStageError::Io)?;
                    let modified = meta.modified().ok();
                    let mode = Some(meta.permissions().mode());
                    let mut guard =
                        orphan_unix::UnlinkAtGuard::new(staging_fd.as_raw_fd(), c_staged.clone());
                    let mut dst =
                        orphan_unix::create_private_file_in_dir(staging_fd.as_raw_fd(), &c_staged)
                            .map_err(OrphanStageError::Io)?;
                    io::copy(&mut src, &mut dst).map_err(OrphanStageError::Io)?;
                    dst.flush().map_err(OrphanStageError::Io)?;
                    let st_after =
                        orphan_unix::fstat_fd(src.as_raw_fd()).map_err(OrphanStageError::Io)?;
                    drop(dst);
                    drop(src);
                    if orphan_unix::stat_identity(&st_after) != exp_stat {
                        return Err(OrphanStageError::Blocked(format!(
                            "refusing to stage tracked file '{rel_path}': file was modified or replaced concurrently"
                        )));
                    }
                    // SAFETY: `parent_fd` is a pinned directory fd and `c_quarantine`
                    // is our unique verified same-dir quarantine entry.
                    let unlink_rc =
                        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_quarantine.as_ptr(), 0) };
                    if unlink_rc != 0 {
                        let unlink_err = io::Error::last_os_error();
                        if unlink_err.kind() != io::ErrorKind::NotFound {
                            return Err(OrphanStageError::Io(unlink_err));
                        }
                    }
                    guard.disarm();
                    Ok((modified, mode))
                })();
                let (modified, mode) = match copy_result {
                    Ok(meta) => meta,
                    Err(err) => {
                        return Err(put_back_quarantined_entry(
                            parent_fd.as_raw_fd(),
                            leaf,
                            &c_quarantine,
                            rel_path,
                            err,
                        ));
                    }
                };
                self.moved.push((
                    rel_path.to_string(),
                    CleanStagedKind::CopiedFile {
                        staged_name,
                        modified,
                        mode,
                    },
                ));
                Ok(true)
            }
        }
    }

    #[cfg(not(unix))]
    fn stage_remove(
        &mut self,
        idx: usize,
        rel_path: &str,
        abs: &std::path::Path,
    ) -> std::io::Result<bool> {
        use std::{fs, io};

        let staged_name = format!("{idx:08}.entry");
        let staged = self.dir.join(&staged_name);
        match fs::rename(abs, &staged) {
            Ok(()) => {
                self.moved.push((
                    rel_path.to_string(),
                    CleanStagedKind::Renamed { staged_name },
                ));
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) if is_cross_device_link(&err) => {
                // Cross-device fallback (e.g. separate `.libra` mount): inspect
                // without following symlinks and preserve link target / mtime.
                let meta = fs::symlink_metadata(abs)?;
                if meta.file_type().is_symlink()
                    || crate::utils::worktree_blob::metadata_is_directory_reparse(&meta)
                {
                    let target = fs::read_link(abs)?;
                    #[cfg(windows)]
                    let is_dir = {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                        (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
                    };
                    #[cfg(windows)]
                    if is_dir {
                        fs::remove_dir(abs)?;
                    } else {
                        crate::utils::atomic_write::remove_file_allow_readonly(abs)?;
                    }
                    #[cfg(not(windows))]
                    crate::utils::atomic_write::remove_file_allow_readonly(abs)?;
                    self.moved.push((
                        rel_path.to_string(),
                        CleanStagedKind::Symlink {
                            target,
                            #[cfg(windows)]
                            is_dir,
                        },
                    ));
                } else {
                    let modified = meta.modified().ok();
                    fs::copy(abs, &staged)?;
                    crate::utils::atomic_write::remove_file_allow_readonly(abs)?;
                    self.moved.push((
                        rel_path.to_string(),
                        CleanStagedKind::CopiedFile {
                            staged_name,
                            modified,
                        },
                    ));
                }
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    fn restore_all(&self, workdir: &std::path::Path) -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::{ffi::CString, os::fd::AsRawFd};

            let staging_fd = self
                .dir_fd
                .as_ref()
                .ok_or_else(|| "orphan rollback staging directory already closed".to_string())?;
            let root_fd = crate::utils::beneath::open_root(workdir)
                .map_err(|err| format!("failed to open workdir root for rollback: {err}"))?;

            let mut restore_errors: Vec<String> = Vec::new();
            for (rel_path, kind) in self.moved.iter().rev() {
                let (parents, leaf) = match parse_orphan_tracked_path(rel_path) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        restore_errors.push(format!("unsafe rollback path '{rel_path}': {err}"));
                        continue;
                    }
                };
                let parent_fd = match orphan_unix::ensure_pinned_parent_dir_for_restore(
                    &root_fd, &parents, rel_path,
                ) {
                    Ok(fd) => fd,
                    Err(err) => {
                        restore_errors.push(err);
                        continue;
                    }
                };
                let c_leaf = match orphan_unix::to_cstr(&leaf) {
                    Ok(c) => c,
                    Err(err) => {
                        restore_errors.push(format!("invalid leaf name for '{rel_path}': {err}"));
                        continue;
                    }
                };
                match kind {
                    CleanStagedKind::Renamed { staged_name } => {
                        let c_staged = match CString::new(staged_name.as_str()) {
                            Ok(c) => c,
                            Err(err) => {
                                restore_errors
                                    .push(format!("invalid staged name for '{rel_path}': {err}"));
                                continue;
                            }
                        };
                        if let Err(err) = orphan_unix::renameat_noreplace(
                            staging_fd.as_raw_fd(),
                            &c_staged,
                            parent_fd.as_raw_fd(),
                            &c_leaf,
                        ) {
                            restore_errors.push(format!("failed to restore '{rel_path}': {err}"));
                        }
                    }
                    CleanStagedKind::CopiedFile {
                        staged_name,
                        modified,
                        mode,
                    } => {
                        let c_staged = match CString::new(staged_name.as_str()) {
                            Ok(c) => c,
                            Err(err) => {
                                restore_errors
                                    .push(format!("invalid staged name for '{rel_path}': {err}"));
                                continue;
                            }
                        };
                        let mut src = match orphan_unix::openat_reg_readonly_nohang(
                            staging_fd.as_raw_fd(),
                            &c_staged,
                        ) {
                            Ok(file) => file,
                            Err(err) => {
                                restore_errors.push(format!(
                                    "failed to open staged copy for '{rel_path}': {err}"
                                ));
                                continue;
                            }
                        };
                        if let Err(err) = orphan_unix::atomic_restore_regular_file_in_dir(
                            parent_fd.as_raw_fd(),
                            &c_leaf,
                            &mut src,
                            *mode,
                            *modified,
                        ) {
                            restore_errors.push(format!("failed to restore '{rel_path}': {err}"));
                            continue;
                        }
                        drop(src);
                        // SAFETY: `staging_fd` is a pinned directory fd and `c_staged` is a single component.
                        unsafe {
                            libc::unlinkat(staging_fd.as_raw_fd(), c_staged.as_ptr(), 0);
                        }
                    }
                    CleanStagedKind::Symlink { target_bytes } => {
                        let c_target = match CString::new(target_bytes.as_slice()) {
                            Ok(c) => c,
                            Err(err) => {
                                restore_errors.push(format!(
                                    "invalid symlink target for '{rel_path}': {err}"
                                ));
                                continue;
                            }
                        };
                        if let Err(err) = orphan_unix::restore_symlink_noreplace_in_dir(
                            parent_fd.as_raw_fd(),
                            &c_leaf,
                            &c_target,
                        ) {
                            restore_errors
                                .push(format!("failed to restore symlink '{rel_path}': {err}"));
                        }
                    }
                }
            }
            if !restore_errors.is_empty() {
                return Err(restore_errors.join("; "));
            }
            Ok(())
        }

        #[cfg(not(unix))]
        {
            use std::{fs, io};

            let mut restore_errors: Vec<String> = Vec::new();
            for (rel_path, kind) in self.moved.iter().rev() {
                let abs = workdir.join(rel_path);
                if let Some(parent) = abs.parent()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    restore_errors.push(format!(
                        "failed to recreate parent dir for '{rel_path}': {err}"
                    ));
                    continue;
                }
                match fs::symlink_metadata(&abs) {
                    Ok(_) => {
                        restore_errors.push(format!(
                            "failed to restore '{rel_path}': refusing to overwrite concurrently created worktree entry during rollback"
                        ));
                        continue;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => {
                        restore_errors.push(format!(
                            "failed to inspect rollback destination '{rel_path}': {err}"
                        ));
                        continue;
                    }
                }
                match kind {
                    CleanStagedKind::Renamed { staged_name } => {
                        let staged = self.dir.join(staged_name);
                        if let Err(err) = fs::rename(&staged, &abs) {
                            restore_errors.push(format!("failed to restore '{rel_path}': {err}"));
                        }
                    }
                    CleanStagedKind::CopiedFile {
                        staged_name,
                        modified,
                    } => {
                        let staged = self.dir.join(staged_name);
                        let copy_res = (|| -> io::Result<()> {
                            let mut src = fs::File::open(&staged)?;
                            let mut dst = fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&abs)?;
                            io::copy(&mut src, &mut dst)?;
                            if let Some(mtime) = modified {
                                dst.set_modified(*mtime)?;
                            }
                            Ok(())
                        })();
                        if let Err(err) = copy_res {
                            restore_errors.push(format!("failed to restore '{rel_path}': {err}"));
                            continue;
                        }
                        let _ = fs::remove_file(&staged);
                    }
                    CleanStagedKind::Symlink {
                        target,
                        #[cfg(windows)]
                        is_dir,
                    } => {
                        #[cfg(windows)]
                        {
                            let res = if *is_dir {
                                std::os::windows::fs::symlink_dir(target, &abs)
                            } else {
                                std::os::windows::fs::symlink_file(target, &abs)
                            };
                            if let Err(err) = res {
                                restore_errors
                                    .push(format!("failed to restore symlink '{rel_path}': {err}"));
                            }
                        }
                        #[cfg(not(windows))]
                        {
                            let _ = target;
                            restore_errors.push(format!(
                                "symlink rollback is unsupported on this platform for '{rel_path}'"
                            ));
                        }
                    }
                }
            }
            if !restore_errors.is_empty() {
                return Err(restore_errors.join("; "));
            }
            Ok(())
        }
    }

    fn cleanup(&mut self) {
        #[cfg(unix)]
        {
            self.dir_fd.take();
        }
        cleanup_orphan_artifact_dir(&self.dir, "orphan rollback staging");
    }
}

fn is_cross_device_link(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(windows)]
    {
        // ERROR_NOT_SAME_DEVICE = 17
        err.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

struct OrphanRemoveError {
    message: String,
    code: StableErrorCode,
    preserve_artifacts: bool,
}

async fn execute_orphan_clear_and_head_publish<F, Fut>(
    workdir: &std::path::Path,
    index_path: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    mut clean_staging: Option<CleanOrphanRollbackStaging>,
    #[allow(unused_mut)] mut recovery_record: Option<OrphanRecoveryRecord>,
    publish_head: F,
) -> Result<(), SwitchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), SwitchError>>,
{
    use std::io;

    #[cfg(unix)]
    let root_fd = match crate::utils::beneath::open_root(workdir) {
        Ok(fd) => fd,
        Err(err) => {
            if let Some(record) = recovery_record {
                let dir = record.dir.clone();
                drop(record);
                cleanup_orphan_artifact_dir(&dir, "orphan recovery");
            }
            if let Some(mut staging) = clean_staging {
                staging.cleanup();
            }
            return Err(SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to open working tree root '{}': {err}",
                    workdir.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
    };

    #[cfg(unix)]
    type PinnedAncestorEntry = (std::fs::File, std::ffi::CString);
    #[cfg(unix)]
    type OrphanRemoveOutcome = Result<Option<Vec<PinnedAncestorEntry>>, OrphanRemoveError>;
    #[cfg(not(unix))]
    type OrphanRemoveOutcome = Result<Option<std::path::PathBuf>, OrphanRemoveError>;

    let mut deleted_indices: Vec<usize> = Vec::new();
    for (idx, rel_path) in delete_targets.iter().enumerate() {
        #[cfg(unix)]
        let remove_outcome: OrphanRemoveOutcome = {
            use std::os::fd::AsRawFd;

            match parse_orphan_tracked_path(rel_path) {
                Err(err) => Err(OrphanRemoveError {
                    message: err.to_string(),
                    code: StableErrorCode::ConflictOperationBlocked,
                    preserve_artifacts: false,
                }),
                Ok((parents, leaf)) => {
                    match orphan_unix::lookup_pinned_parent_dir(&root_fd, &parents) {
                        Ok(orphan_unix::PinnedParentLookup::SymlinkAncestor(ancestor)) => {
                            Err(OrphanRemoveError {
                                message: format!(
                                    "refusing to traverse symbolic link ancestor '{}' while clearing '{rel_path}'",
                                    ancestor.display()
                                ),
                                code: StableErrorCode::ConflictOperationBlocked,
                                preserve_artifacts: false,
                            })
                        }
                        Ok(orphan_unix::PinnedParentLookup::Missing) => Ok(None),
                        Ok(orphan_unix::PinnedParentLookup::Found {
                            parent_fd,
                            ancestors,
                        }) => match orphan_unix::to_cstr(&leaf) {
                            Err(err) => Err(OrphanRemoveError {
                                message: format!(
                                    "failed to remove tracked file '{rel_path}': {err}"
                                ),
                                code: StableErrorCode::ConflictOperationBlocked,
                                preserve_artifacts: false,
                            }),
                            Ok(c_leaf) => {
                                let res: Result<bool, OrphanStageError> =
                                    if let Some(ref mut staging) = clean_staging {
                                        staging
                                            .stage_remove_pinned(idx, rel_path, &parent_fd, &c_leaf)
                                    } else if let Some(ref mut record) = recovery_record {
                                        remove_entry_matching_recovery_snapshot(
                                            idx, rel_path, &parent_fd, &c_leaf, record,
                                        )
                                    } else {
                                        // SAFETY: `parent_fd` is a pinned no-follow directory fd and
                                        // `c_leaf` is a single entry name. `unlinkat` never follows
                                        // symlinks at `c_leaf`.
                                        let rc = unsafe {
                                            libc::unlinkat(
                                                parent_fd.as_raw_fd(),
                                                c_leaf.as_ptr(),
                                                0,
                                            )
                                        };
                                        if rc == 0 {
                                            Ok(true)
                                        } else {
                                            let err = io::Error::last_os_error();
                                            if err.kind() == io::ErrorKind::NotFound {
                                                Ok(false)
                                            } else {
                                                Err(OrphanStageError::Io(err))
                                            }
                                        }
                                    };
                                drop(parent_fd);
                                match res {
                                    Ok(true) => Ok(Some(ancestors)),
                                    Ok(false) => Ok(None),
                                    Err(OrphanStageError::Blocked(msg)) => Err(OrphanRemoveError {
                                        message: msg,
                                        code: StableErrorCode::ConflictOperationBlocked,
                                        preserve_artifacts: false,
                                    }),
                                    Err(OrphanStageError::BlockedPreserveArtifacts(msg)) => {
                                        Err(OrphanRemoveError {
                                            message: msg,
                                            code: StableErrorCode::ConflictOperationBlocked,
                                            preserve_artifacts: true,
                                        })
                                    }
                                    Err(OrphanStageError::Io(err)) => Err(OrphanRemoveError {
                                        message: format!(
                                            "failed to remove tracked file '{rel_path}': {err}"
                                        ),
                                        code: StableErrorCode::IoWriteFailed,
                                        preserve_artifacts: false,
                                    }),
                                }
                            }
                        },
                        Err(err) => Err(OrphanRemoveError {
                            message: format!("failed to remove tracked file '{rel_path}': {err}"),
                            code: StableErrorCode::IoWriteFailed,
                            preserve_artifacts: false,
                        }),
                    }
                }
            }
        };

        #[cfg(not(unix))]
        let remove_outcome: OrphanRemoveOutcome = {
            match check_no_symlink_ancestor(workdir, rel_path) {
                Err(err) => Err(OrphanRemoveError {
                    message: err.to_string(),
                    code: StableErrorCode::ConflictOperationBlocked,
                    preserve_artifacts: false,
                }),
                Ok(()) => {
                    let abs = workdir.join(rel_path);
                    let remove_res: io::Result<bool> = if let Some(ref mut staging) = clean_staging
                    {
                        staging.stage_remove(idx, rel_path, &abs)
                    } else {
                        match crate::utils::worktree_blob::remove_worktree_entry(&abs) {
                            Ok(()) => Ok(true),
                            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                            Err(err) => Err(err),
                        }
                    };
                    match remove_res {
                        Ok(true) => Ok(Some(abs)),
                        Ok(false) => Ok(None),
                        Err(err) => Err(OrphanRemoveError {
                            message: format!("failed to remove tracked file '{rel_path}': {err}"),
                            code: StableErrorCode::IoWriteFailed,
                            preserve_artifacts: false,
                        }),
                    }
                }
            }
        };

        match remove_outcome {
            Ok(Some(prune_target)) => {
                deleted_indices.push(idx);
                #[cfg(unix)]
                orphan_unix::prune_empty_parent_dirs_pinned(prune_target);
                #[cfg(not(unix))]
                prune_empty_parent_dirs(workdir, &prune_target);
            }
            Ok(None) => {
                // Already deleted on disk; treat as deleted per ADR-I1045-01.
            }
            Err(OrphanRemoveError {
                message: delete_msg,
                code: error_code,
                preserve_artifacts,
            }) => {
                if let Some(record) = recovery_record {
                    match restore_worktree_from_recovery_record(workdir, &record, &deleted_indices)
                    {
                        Ok(()) => {
                            if preserve_artifacts {
                                return Err(SwitchError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "{delete_msg}; recovery data kept at '{}'",
                                        record.dir.display()
                                    ))
                                    .with_stable_code(error_code),
                                ));
                            }
                            let dir = record.dir.clone();
                            drop(record);
                            cleanup_orphan_artifact_dir(&dir, "orphan recovery");
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(delete_msg).with_stable_code(error_code),
                            ));
                        }
                        Err(restore_err) => {
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(format!(
                                    "{delete_msg}; rollback failed ({restore_err}); recovery data kept at '{}'",
                                    record.dir.display()
                                ))
                                .with_stable_code(StableErrorCode::IoWriteFailed),
                            ));
                        }
                    }
                } else if let Some(mut staging) = clean_staging {
                    match staging.restore_all(workdir) {
                        Ok(()) => {
                            if preserve_artifacts {
                                return Err(SwitchError::DelegatedCli(
                                    CliError::fatal(format!(
                                        "{delete_msg}; staged files kept at '{}'",
                                        staging.dir.display()
                                    ))
                                    .with_stable_code(error_code),
                                ));
                            }
                            staging.cleanup();
                        }
                        Err(restore_err) => {
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(format!(
                                    "{delete_msg}; rollback failed ({restore_err}); staged files kept at '{}'",
                                    staging.dir.display()
                                ))
                                .with_stable_code(StableErrorCode::IoWriteFailed),
                            ));
                        }
                    }
                }
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(delete_msg).with_stable_code(error_code),
                ));
            }
        }
    }

    if let Err(err) = publish_empty_index_atomically(index_path) {
        let idx_msg = format!("failed to publish empty index for orphan switch: {err}");
        if let Some(record) = recovery_record {
            match restore_worktree_from_recovery_record(workdir, &record, &deleted_indices) {
                Ok(()) => {
                    let dir = record.dir.clone();
                    drop(record);
                    cleanup_orphan_artifact_dir(&dir, "orphan recovery");
                    return Err(SwitchError::DelegatedCli(
                        CliError::fatal(idx_msg).with_stable_code(StableErrorCode::IoWriteFailed),
                    ));
                }
                Err(restore_err) => {
                    return Err(SwitchError::DelegatedCli(
                        CliError::fatal(format!(
                            "{idx_msg}; rollback failed ({restore_err}); recovery data kept at '{}'",
                            record.dir.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                    ));
                }
            }
        } else if let Some(mut staging) = clean_staging {
            match staging.restore_all(workdir) {
                Ok(()) => {
                    staging.cleanup();
                }
                Err(restore_err) => {
                    return Err(SwitchError::DelegatedCli(
                        CliError::fatal(format!(
                            "{idx_msg}; rollback failed ({restore_err}); staged files kept at '{}'",
                            staging.dir.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                    ));
                }
            }
        }
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(idx_msg).with_stable_code(StableErrorCode::IoWriteFailed),
        ));
    }

    if let Err(head_err) = publish_head().await {
        let mut rollback_errors: Vec<String> = Vec::new();
        if let Err(idx_restore_err) = restore_original_index_bytes(index_path, orig_index_bytes) {
            rollback_errors.push(format!("index restore failed: {idx_restore_err}"));
        }
        if let Some(record) = recovery_record {
            if let Err(wt_restore_err) =
                restore_worktree_from_recovery_record(workdir, &record, &deleted_indices)
            {
                rollback_errors.push(format!(
                    "worktree restore failed ({wt_restore_err}); recovery data kept at '{}'",
                    record.dir.display()
                ));
            } else if rollback_errors.is_empty() {
                let dir = record.dir.clone();
                drop(record);
                cleanup_orphan_artifact_dir(&dir, "orphan recovery");
            }
        } else if let Some(mut staging) = clean_staging {
            if let Err(wt_restore_err) = staging.restore_all(workdir) {
                rollback_errors.push(format!(
                    "worktree restore failed ({wt_restore_err}); staged files kept at '{}'",
                    staging.dir.display()
                ));
            } else if rollback_errors.is_empty() {
                staging.cleanup();
            }
        }
        if !rollback_errors.is_empty() {
            return Err(SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "failed to publish orphan HEAD ({head_err}); {}",
                    rollback_errors.join("; ")
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed),
            ));
        }
        return Err(head_err);
    }

    if let Some(record) = recovery_record {
        let dir = record.dir.clone();
        drop(record);
        cleanup_orphan_artifact_dir(&dir, "orphan recovery");
    }
    if let Some(mut staging) = clean_staging {
        staging.cleanup();
    }

    Ok(())
}

fn clear_index_atomically_for_checkout(index_path: &std::path::Path) -> Result<(), SwitchError> {
    match std::fs::symlink_metadata(index_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(SwitchError::DelegatedCli(
                CliError::fatal("refusing to overwrite symbolic link index")
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(SwitchError::DelegatedCli(
                CliError::fatal(format!("failed to inspect index metadata: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            ));
        }
    }

    let parent = index_path.parent().ok_or_else(|| {
        SwitchError::DelegatedCli(
            CliError::fatal("index path has no parent directory")
                .with_stable_code(StableErrorCode::IoWriteFailed),
        )
    })?;
    let tmp_file = tempfile::Builder::new()
        .prefix(".index.orphan.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|err| {
            SwitchError::DelegatedCli(
                CliError::fatal(format!("failed to create temporary index file: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            )
        })?;
    let tmp_path = tmp_file.path().to_path_buf();
    let empty = Index::new();
    empty.save(&tmp_path).map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to serialize empty index: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        )
    })?;
    let bytes = std::fs::read(&tmp_path).map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read temporary empty index: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;
    drop(tmp_file);

    crate::utils::atomic_write::write_atomic(index_path, &bytes, true).map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to clear index atomically: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        )
    })?;
    Ok(())
}

pub(crate) async fn switch_to_orphan_branch(
    new_branch_name: String,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    navigation_command: NavigationCommand,
    force: bool,
    output: &OutputConfig,
) -> Result<SwitchOutput, SwitchError> {
    validate_new_branch_request(&new_branch_name, None, false).await?;
    let is_same_name_unborn_checkout = matches!(navigation_command, NavigationCommand::Checkout)
        && previous_branch.as_deref() == Some(new_branch_name.as_str())
        && previous_commit.is_none();
    if previous_branch.as_deref() == Some(new_branch_name.as_str()) && !is_same_name_unborn_checkout
    {
        return Err(SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "cannot create orphan from the currently checked-out branch '{}'",
                new_branch_name
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    let checked_out = Head::branch_checked_out_elsewhere_result(&new_branch_name)
        .await
        .map_err(|error| {
            SwitchError::WorktreeConflict(
                CliError::fatal(format!(
                    "cannot determine whether branch '{new_branch_name}' is checked out in \
                     another worktree: {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt),
            )
        })?;
    if let Some(other) = checked_out {
        return Err(SwitchError::WorktreeConflict(
            CliError::fatal(format!(
                "branch '{new_branch_name}' is already checked out at worktree '{other}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint("choose a different orphan branch name"),
        ));
    }

    if matches!(navigation_command, NavigationCommand::Checkout) {
        if is_same_name_unborn_checkout {
            // Issue #671 (I671-01 / I671-02): rebuilding the currently checked-out
            // unborn orphan branch via `checkout [--force] --orphan <same>` clears
            // the index atomically while leaving HEAD unborn and worktree files intact.
            let index_path = path::index();
            clear_index_atomically_for_checkout(&index_path)?;
        }
        // Normal `checkout --orphan <new>` preserves the index and working tree untouched.
        switch_head_to_unborn_branch(&new_branch_name, navigation_command).await?;
    } else {
        // `switch --orphan` clears the index and removes tracked worktree files
        // per ADR-I1045-01; without `--discard-changes`/`-f`, require a clean tree.
        if !force {
            ensure_clean_status(output).await?;
        }
        let workdir = util::try_working_dir().map_err(|err| {
            SwitchError::DelegatedCli(
                CliError::fatal(format!("failed to locate working tree: {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            )
        })?;
        let storage_dir = util::try_get_storage_path(None)
            .map_err(|_| SwitchError::DelegatedCli(CliError::repo_not_found()))?;
        let index_path = path::index();
        let orig_index_bytes = match std::fs::read(&index_path) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(SwitchError::DelegatedCli(
                    CliError::fatal(format!("failed to read index snapshot: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                ));
            }
        };
        let index = if orig_index_bytes.is_some() {
            Index::load(&index_path).map_err(|err| {
                SwitchError::DelegatedCli(
                    CliError::fatal(format!("failed to load index: {err}"))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                )
            })?
        } else {
            Index::new()
        };

        let delete_targets = collect_orphan_delete_targets(&workdir, &index)?;
        let (clean_staging, recovery_record) = if force {
            (
                None,
                Some(write_orphan_recovery_record(
                    &storage_dir,
                    &workdir,
                    &delete_targets,
                    orig_index_bytes.as_deref(),
                    previous_branch.as_deref(),
                    previous_commit.as_deref(),
                )?),
            )
        } else if !delete_targets.is_empty() {
            (
                Some(CleanOrphanRollbackStaging::create_for_targets(
                    &storage_dir,
                    &workdir,
                    &delete_targets,
                )?),
                None,
            )
        } else {
            (None, None)
        };

        let branch_for_head = new_branch_name.clone();
        execute_orphan_clear_and_head_publish(
            &workdir,
            &index_path,
            &delete_targets,
            orig_index_bytes.as_deref(),
            clean_staging,
            recovery_record,
            || async move { switch_head_to_unborn_branch(&branch_for_head, navigation_command).await },
        )
        .await?;
    }

    Ok(SwitchOutput {
        previous_branch,
        previous_commit,
        branch: Some(new_branch_name),
        commit: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
        created: true,
        detached: false,
        unborn: true,
        already_on: false,
        tracking: None,
    })
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NavigationCommand {
    Switch,
    Checkout,
}

fn navigation_reflog_action(command: NavigationCommand, from: String, to: String) -> ReflogAction {
    match command {
        NavigationCommand::Switch => ReflogAction::Switch { from, to },
        NavigationCommand::Checkout => ReflogAction::Checkout { from, to },
    }
}

fn short_object_id(hash: ObjectHash) -> String {
    hash.to_string().chars().take(7).collect()
}

async fn current_navigation_state<C>(db: &C) -> Result<(String, String), SwitchError>
where
    C: sea_orm::ConnectionTrait,
{
    let old_oid = Head::current_commit_result_with_conn(db)
        .await
        .map_err(map_branch_store_error)?
        .map(|oid| oid.to_string())
        .unwrap_or_else(|| ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string());
    let from = match Head::current_result_with_conn(db)
        .await
        .map_err(map_branch_store_error)?
    {
        Head::Branch(name) => name,
        Head::Detached(hash) => short_object_id(hash),
    };
    Ok((old_oid, from))
}

async fn current_navigation_state_auto() -> Result<(String, String), SwitchError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
            let old_oid = Head::current_commit_for_scope_result_with_store(&*store, &scope)
                .await
                .map_err(map_branch_store_error)?
                .map(|oid| oid.to_string())
                .unwrap_or_else(|| {
                    ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                });
            let from = match Head::current_for_scope_result_with_store(&*store, &scope)
                .await
                .map_err(map_branch_store_error)?
            {
                Head::Branch(name) => name,
                Head::Detached(hash) => short_object_id(hash),
            };
            Ok((old_oid, from))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            current_navigation_state(&db).await
        }
    }
}

async fn update_head_with_reflog_auto(
    new_head: Head,
    context: ReflogContext,
) -> Result<(), SwitchError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            let head_reflog = Reflog::build_reflog_write_with_store(
                &*config_store,
                &context,
                crate::internal::reflog::HEAD,
            )
            .await
            .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            let key = crate::storage::git_store::RefKey::LocalHead {
                worktree_id: crate::utils::util::current_worktree_id(),
            };
            let existing = git_store
                .get_ref(&key)
                .await
                .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            let target = match new_head {
                Head::Branch(name) => crate::storage::git_store::RefTarget::Symbolic(name),
                Head::Detached(oid) => {
                    crate::storage::git_store::RefTarget::Direct(oid.to_string())
                }
            };
            let outcome = git_store
                .update_ref_cas(&key, existing.as_ref(), Some(&target), &[head_reflog])
                .await
                .map_err(|error| SwitchError::HeadUpdate(error.to_string()))?;
            if !matches!(
                outcome,
                crate::storage::git_store::RefCasOutcome::Applied { .. }
            ) {
                return Err(SwitchError::HeadUpdate(
                    "concurrent HEAD update during switch".to_string(),
                ));
            }
            Ok(())
        }
        crate::storage::StorageBackendKind::Sqlite => with_reflog(
            context,
            move |txn: &sea_orm::DatabaseTransaction| {
                let new_head = new_head.clone();
                Box::pin(async move {
                    Head::update_result_with_conn(txn, new_head, None)
                        .await
                        .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))
                })
            },
            false,
        )
        .await
        .map_err(|error| SwitchError::HeadUpdate(error.to_string())),
    }
}

pub(crate) async fn switch_head_to_unborn_branch(
    branch_name: &str,
    navigation_command: NavigationCommand,
) -> Result<(), SwitchError> {
    let attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
        SwitchError::HeadUpdate(format!("cannot acquire the branch-attach lock: {error}"))
    })?;
    switch_head_to_unborn_branch_under_attach_lock(branch_name, navigation_command, &attach_lock)
        .await
}

pub(crate) async fn switch_head_to_unborn_branch_under_attach_lock(
    branch_name: &str,
    navigation_command: NavigationCommand,
    _attach_lock: &crate::utils::util::BranchAttachLockGuard,
) -> Result<(), SwitchError> {
    if let Some(other) = Head::branch_checked_out_elsewhere_result(branch_name)
        .await
        .map_err(|error| {
            SwitchError::WorktreeConflict(
                CliError::fatal(format!(
                    "cannot determine whether branch '{branch_name}' is checked out in another worktree: {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt),
            )
        })?
    {
        return Err(SwitchError::WorktreeConflict(
            CliError::fatal(format!(
                "branch '{branch_name}' is already checked out at worktree '{other}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        ));
    }
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;

    let action =
        navigation_reflog_action(navigation_command, from_ref_name, branch_name.to_string());
    let context = ReflogContext {
        old_oid,
        new_oid: ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string(),
        action,
    };
    update_head_with_reflog_auto(Head::Branch(branch_name.to_string()), context).await
}

/// Choose the target label written to the HEAD reflog (`moving from <from> to <to>`)
/// when detaching HEAD. Preserves user-supplied tag/ref names (e.g. `fromtag`) so
/// `libra branch` can render `(HEAD detached at/from fromtag)`, while falling back
/// to the abbreviated OID for bare `--detach`, `-`, or raw hex OIDs.
fn detached_reflog_target(target_label: Option<&str>, commit_hash: ObjectHash) -> String {
    let Some(raw) = target_label.map(str::trim).filter(|s| !s.is_empty()) else {
        return short_object_id(commit_hash);
    };
    let full_oid = commit_hash.to_string();
    if raw == "-"
        || (raw.len() >= 4
            && raw.len() <= full_oid.len()
            && raw.bytes().all(|b| b.is_ascii_hexdigit())
            && full_oid.starts_with(&raw.to_ascii_lowercase()))
    {
        return short_object_id(commit_hash);
    }
    raw.to_string()
}

async fn capture_switch_restore_snapshot(
    target_commit: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<checkout::WorktreeRestoreSnapshot, SwitchError> {
    checkout::WorktreeRestoreSnapshot::capture_and_preflight_with_options(
        target_commit,
        force,
        preserve_paths,
    )
    .await
    .map_err(|error| SwitchError::DelegatedCli(CliError::from(error)))
}

fn rollback_switch_restore(
    snapshot: &mut checkout::WorktreeRestoreSnapshot,
    primary: SwitchError,
) -> SwitchError {
    let conflicts = snapshot.rollback();
    if conflicts.is_empty() {
        return primary;
    }
    SwitchError::DelegatedCli(
        CliError::fatal(format!(
            "{primary}; failed to roll back switch worktree/index: {}",
            conflicts.join("; ")
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed),
    )
}

async fn restore_worktree_for_switch(
    commit_id: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    let progress_mode = restore::RestoreProgressMode::from_output_and_flags(false, output);
    restore::restore_to_commit_for_switch_with_options_and_progress(
        commit_id,
        force,
        preserve_paths,
        progress_mode,
    )
    .await
    .map_err(|error| SwitchError::DelegatedCli(CliError::from(error)))?;
    Ok(())
}

async fn ensure_branch_tip_unchanged(
    branch_name: &str,
    expected_commit: ObjectHash,
) -> Result<(), SwitchError> {
    match Branch::find_branch_result(branch_name, None)
        .await
        .map_err(map_branch_store_error)?
    {
        Some(branch) if branch.commit == expected_commit => Ok(()),
        Some(branch) => Err(SwitchError::HeadUpdate(format!(
            "branch '{branch_name}' moved from {} to {} while the working tree was being updated; retry the switch",
            expected_commit, branch.commit
        ))),
        None => Err(SwitchError::BranchNotFound {
            name: branch_name.to_string(),
            similar: Vec::new(),
        }),
    }
}

async fn ensure_branch_available_for_switch(
    branch_name: &str,
    ignore_other_worktrees: bool,
) -> Result<(), SwitchError> {
    let other_scope = Head::branch_checked_out_anywhere_result(branch_name)
        .await
        .map_err(|error| {
            SwitchError::HeadUpdate(format!(
                "cannot verify whether branch '{branch_name}' is checked out: {error}"
            ))
        })?;
    if let Some(other) = other_scope {
        let hint = if ignore_other_worktrees {
            concat!(
                "Libra does not honor --ignore-other-worktrees (it never allows the same branch ",
                "checked out in two worktrees): switch to a different branch, or use --detach to ",
                "share its tip; if the recorded owner looks stale, inspect it with `libra ",
                "worktree doctor` and settle the registry with `libra worktree repair --confirm`"
            )
        } else {
            "switch to a different branch, or use --detach to share its tip"
        };
        return Err(SwitchError::WorktreeConflict(
            CliError::fatal(format!(
                "branch '{branch_name}' is already checked out at worktree '{other}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(hint),
        ));
    }
    Ok(())
}

pub(crate) async fn checkout_to_commit_with_options(
    commit_hash: ObjectHash,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    target_label: Option<&str>,
) -> Result<ObjectHash, SwitchError> {
    move_to_commit_with_options(
        commit_hash,
        NavigationCommand::Checkout,
        output,
        force,
        preserve_paths,
        target_label,
    )
    .await
}

async fn move_to_commit_with_options(
    commit_hash: ObjectHash,
    navigation_command: NavigationCommand,
    output: &OutputConfig,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    target_label: Option<&str>,
) -> Result<ObjectHash, SwitchError> {
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;

    // Case-collision preflight BEFORE any mutation.
    guard_target_tree_case(&commit_hash)
        .await
        .map_err(SwitchError::CaseCollision)?;
    restore::preflight_worktree_restore_to_commit_with_options(&commit_hash, force, preserve_paths)
        .await
        .map_err(CliError::from)?;

    let mut snapshot = capture_switch_restore_snapshot(commit_hash, force, preserve_paths).await?;
    if let Err(error) =
        restore_worktree_for_switch(commit_hash, force, preserve_paths, output).await
    {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }

    let action = navigation_reflog_action(
        navigation_command,
        from_ref_name,
        detached_reflog_target(target_label, commit_hash),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: commit_hash.to_string(),
        action,
    };
    // Publish HEAD only after the worktree and index are complete. A failed
    // materialization therefore never exposes a moved HEAD, and a failed HEAD
    // publication rolls the materialized tree/index back from the snapshot.
    if let Err(error) = update_head_with_reflog_auto(Head::Detached(commit_hash), context).await {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }
    Ok(commit_hash)
}

/// Detach HEAD at `commit_hash` without restoring the worktree. Used for
/// bare `--detach` (same commit as the current HEAD) and for `checkout -m`
/// after the 3-way merge has already materialized index and worktree.
pub(crate) async fn detach_head_in_place(
    commit_hash: ObjectHash,
    navigation_command: NavigationCommand,
    target_label: Option<&str>,
) -> Result<ObjectHash, SwitchError> {
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;
    let action = navigation_reflog_action(
        navigation_command,
        from_ref_name,
        detached_reflog_target(target_label, commit_hash),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: commit_hash.to_string(),
        action,
    };

    update_head_with_reflog_auto(Head::Detached(commit_hash), context).await?;
    Ok(commit_hash)
}

/// Publish `HEAD -> refs/heads/<branch_name>` without restoring the working
/// tree or index (used by `checkout -m` once the 3-way merge index and
/// worktree have been written, `CSR-12`). Still enforces the repository-wide
/// branch-attach lock and other-worktree ownership check.
pub(crate) async fn update_checkout_head_to_branch_in_place(
    branch_name: &str,
    target_commit_id: ObjectHash,
    ignore_other_worktrees: bool,
) -> Result<(), SwitchError> {
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;
    if from_ref_name == branch_name {
        return Ok(());
    }
    let _attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
        SwitchError::HeadUpdate(format!("cannot acquire the branch-attach lock: {error}"))
    })?;
    let other_scope = Head::branch_checked_out_anywhere_result(branch_name)
        .await
        .map_err(|error| {
            SwitchError::HeadUpdate(format!(
                "cannot verify whether branch '{branch_name}' is checked out: {error}"
            ))
        })?;
    if let Some(other) = other_scope {
        let hint = if ignore_other_worktrees {
            "Libra does not honor --ignore-other-worktrees (it never allows the same branch \
             checked out in two worktrees): switch to a different branch, or use --detach to \
             share its tip; if the recorded owner looks stale, inspect it with `libra \
             worktree doctor` and settle the registry with `libra worktree repair --confirm`"
        } else {
            "switch to a different branch, or use --detach to share its tip"
        };
        return Err(SwitchError::WorktreeConflict(
            CliError::fatal(format!(
                "branch '{branch_name}' is already checked out at worktree '{other}'"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(hint),
        ));
    }
    let action = navigation_reflog_action(
        NavigationCommand::Checkout,
        from_ref_name,
        branch_name.to_string(),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: target_commit_id.to_string(),
        action,
    };
    update_head_with_reflog_auto(Head::Branch(branch_name.to_string()), context).await
}

pub(crate) async fn checkout_to_branch_with_options(
    branch_name: String,
    target_commit_id: ObjectHash,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<ObjectHash, SwitchError> {
    move_to_resolved_branch_with_options(
        ResolvedSwitchBranch {
            name: branch_name,
            commit: target_commit_id,
        },
        NavigationCommand::Checkout,
        output,
        ignore_other_worktrees,
        force,
        preserve_paths,
    )
    .await
}

/// Capture `(old_oid, from_ref_name)` for a checkout HEAD reflog entry while
/// the caller coordinates branch ref mutation and HEAD publication under
/// `branch-attach.lock`.
pub(crate) async fn current_checkout_navigation_state() -> Result<(String, String), SwitchError> {
    current_navigation_state_auto().await
}

/// Publish `HEAD -> refs/heads/<branch_name>` with its checkout reflog entry
/// while the caller already holds the repository-wide `branch-attach.lock`.
///
/// Callers (`checkout -b` / `checkout -B`) must verify branch ownership and
/// update/create the branch ref under the SAME held lock before invoking this
/// helper so no concurrent worktree can observe or claim the branch in between.
pub(crate) async fn publish_checkout_head_under_attach_lock(
    branch_name: &str,
    target_commit_id: ObjectHash,
    old_oid: String,
    from_ref_name: String,
    _attach_lock: &crate::utils::util::BranchAttachLockGuard,
) -> Result<(), SwitchError> {
    let action = navigation_reflog_action(
        NavigationCommand::Checkout,
        from_ref_name,
        branch_name.to_string(),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: target_commit_id.to_string(),
        action,
    };
    // `log_for_branch` is `false`: checkout records the movement in HEAD's reflog.
    update_head_with_reflog_auto(Head::Branch(branch_name.to_string()), context).await
}

async fn move_to_resolved_branch_with_options(
    target_branch: ResolvedSwitchBranch,
    navigation_command: NavigationCommand,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
) -> Result<ObjectHash, SwitchError> {
    let ResolvedSwitchBranch {
        name: branch_name,
        commit: target_commit_id,
    } = target_branch;
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;
    if is_internal_switch_target(&branch_name) {
        return Err(SwitchError::InternalBranchBlocked(branch_name));
    }

    if !force && from_ref_name == branch_name {
        // No-op: already on the target branch. The "Already on" message is
        // rendered by render_switch_output() based on the `already_on` flag,
        // so we must not emit anything here (it would corrupt --json stdout).
        return Ok(target_commit_id);
    }

    if from_ref_name == branch_name {
        // `--force` on the current branch (`CSR-12` AC6, `CSR-29`, `CSR-14`):
        // HEAD already points here, so skip the cross-worktree claim and
        // force-restore the working tree and index to `target_commit_id`.
        guard_target_tree_case(&target_commit_id)
            .await
            .map_err(SwitchError::CaseCollision)?;
        restore::preflight_worktree_restore_to_commit_with_options(
            &target_commit_id,
            true,
            preserve_paths,
        )
        .await
        .map_err(CliError::from)?;
        let mut snapshot =
            capture_switch_restore_snapshot(target_commit_id, true, preserve_paths).await?;
        if let Err(error) =
            restore_worktree_for_switch(target_commit_id, true, preserve_paths, output).await
        {
            return Err(rollback_switch_restore(&mut snapshot, error));
        }
        return Ok(target_commit_id);
    }

    // Part C W0 (§C.11): branches are SHARED across worktrees, so refuse
    // switching to a branch already checked out in another worktree. Hold the
    // repository-wide branch-attach lock for the preflight check; it is
    // reacquired around the final HEAD publication below so the potentially
    // slow worktree materialization does not block other worktree operations.
    {
        let _attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
            SwitchError::HeadUpdate(format!("cannot acquire the branch-attach lock: {error}"))
        })?;
        ensure_branch_available_for_switch(&branch_name, ignore_other_worktrees).await?;
    }

    // Case-collision preflight BEFORE any mutation (see the detached flow).
    guard_target_tree_case(&target_commit_id)
        .await
        .map_err(SwitchError::CaseCollision)?;
    restore::preflight_worktree_restore_to_commit_with_options(
        &target_commit_id,
        force,
        preserve_paths,
    )
    .await
    .map_err(CliError::from)?;

    let mut snapshot =
        capture_switch_restore_snapshot(target_commit_id, force, preserve_paths).await?;
    if let Err(error) =
        restore_worktree_for_switch(target_commit_id, force, preserve_paths, output).await
    {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }

    // Re-acquire the attach lock only for the final ownership recheck and HEAD
    // publication. If another worktree claimed the branch while materializing,
    // roll the worktree/index back instead of publishing a conflicting HEAD.
    let _attach_lock = match crate::utils::util::acquire_branch_attach_lock() {
        Ok(lock) => lock,
        Err(error) => {
            return Err(rollback_switch_restore(
                &mut snapshot,
                SwitchError::HeadUpdate(format!("cannot acquire the branch-attach lock: {error}")),
            ));
        }
    };
    if let Err(error) =
        ensure_branch_available_for_switch(&branch_name, ignore_other_worktrees).await
    {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }
    if let Err(error) = ensure_branch_tip_unchanged(&branch_name, target_commit_id).await {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }

    let action = navigation_reflog_action(navigation_command, from_ref_name, branch_name.clone());
    let context = ReflogContext {
        old_oid,
        new_oid: target_commit_id.to_string(),
        action,
    };

    // `log_for_branch` is `false`. This is the key insight for `switch`/`checkout`.
    if let Err(error) =
        update_head_with_reflog_auto(Head::Branch(branch_name.clone()), context).await
    {
        return Err(rollback_switch_restore(&mut snapshot, error));
    }
    drop(_attach_lock);
    Ok(target_commit_id)
}

/// Case-collision preflight for tree materialization (lore.md 1.14): list
/// the target commit's tree paths and run the fold-collision guard BEFORE
/// any worktree write (shared by switch and checkout — both restore paths).
pub(crate) async fn guard_target_tree_case(
    commit_id: &ObjectHash,
) -> Result<(), crate::utils::error::CliError> {
    use crate::{
        command::load_object,
        utils::{error::StableErrorCode, object_ext::TreeExt},
    };
    let commit: git_internal::internal::object::commit::Commit =
        load_object(commit_id).map_err(|error| {
            crate::utils::error::CliError::fatal(format!(
                "failed to load commit {commit_id}: {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    let Some(tree) = git_internal::internal::object::tree::Tree::try_load(&commit.tree_id) else {
        return Err(crate::utils::error::CliError::fatal(format!(
            "failed to load tree {}",
            commit.tree_id
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    };
    let paths: Vec<String> = tree
        .get_plain_items()?
        .into_iter()
        .map(|(path, _)| crate::utils::util::path_to_string(&path))
        .collect();
    crate::utils::path_case::guard_tree_case_collisions(&paths).await?;
    if let Ok(workdir) = crate::utils::util::try_working_dir() {
        libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &paths).await?;
    }
    Ok(())
}

pub(crate) async fn restore_to_commit(
    commit_id: ObjectHash,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    let empty_preserve = HashSet::new();
    restore_to_commit_with_options(commit_id, false, &empty_preserve, output).await
}

pub(crate) async fn restore_to_commit_with_options(
    commit_id: ObjectHash,
    force: bool,
    preserve_paths: &HashSet<PathBuf>,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    let progress_mode = restore::RestoreProgressMode::from_output_and_flags(false, output);
    restore::restore_to_commit_with_options_and_progress(
        commit_id,
        force,
        preserve_paths,
        progress_mode,
    )
    .await
    .map_err(CliError::from)?;
    Ok(())
}

fn render_switch_output(result: &SwitchOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("switch", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    if result.already_on {
        if let Some(branch) = &result.branch {
            println!("Already on '{}'", branch);
        }
    } else if result.detached {
        println!("HEAD is now at {}", &result.commit[..7]);
    } else if result.created {
        println!(
            "Switched to a new branch '{}'",
            result.branch.as_deref().unwrap_or_default()
        );
    } else if let Some(branch) = &result.branch {
        println!("Switched to branch '{}'", branch);
    }

    Ok(())
}

async fn current_switch_state() -> Result<(Option<String>, Option<String>), SwitchError> {
    let branch = match Head::current_result()
        .await
        .map_err(map_branch_store_error)?
    {
        Head::Branch(name) => Some(name),
        Head::Detached(_) => None,
    };
    let commit = Head::current_commit_result()
        .await
        .map_err(map_branch_store_error)?
        .map(|hash| hash.to_string());
    Ok((branch, commit))
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::command::restore::RestoreArgs;

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`SwitchError`]. These strings are used directly as
    /// the `CliError` message via `From<SwitchError> for CliError` and
    /// surface in both human and `--json` envelopes.
    ///
    /// Source-chained variants (StatusCheck, CommitResolve, BranchCreate,
    /// HeadUpdate, DelegatedCli) wrap upstream error messages and are
    /// intentionally skipped — their `{0}` slot is owned by the wrapped
    /// type.
    #[test]
    fn switch_error_display_pins_static_message_variants() {
        assert_eq!(
            SwitchError::MissingTrackTarget.to_string(),
            "remote branch name is required",
        );
        assert_eq!(
            SwitchError::MissingDetachTarget.to_string(),
            "branch name is required when using --detach",
        );
        assert_eq!(
            SwitchError::UnbornHead.to_string(),
            "You are on a branch yet to be born",
        );
        assert_eq!(
            SwitchError::MissingBranchName.to_string(),
            "branch name is required",
        );
        assert_eq!(
            SwitchError::BranchNotFound {
                name: "topic/x".to_string(),
                similar: vec![],
            }
            .to_string(),
            "branch 'topic/x' not found",
        );
        assert_eq!(
            SwitchError::GotRemoteBranch("origin/main".to_string()).to_string(),
            "a branch is expected, got remote branch 'origin/main'",
        );
        assert_eq!(
            SwitchError::RemoteBranchNotFound {
                remote: "origin".to_string(),
                branch: "feature".to_string(),
            }
            .to_string(),
            "remote branch 'origin/feature' not found",
        );
        assert_eq!(
            SwitchError::InvalidRemoteBranch("garbage".to_string()).to_string(),
            "invalid remote branch 'garbage'",
        );
        assert_eq!(
            SwitchError::AmbiguousGuessRemote {
                branch: "feature".to_string(),
                remotes: vec!["origin".to_string(), "upstream".to_string()],
            }
            .to_string(),
            "'feature' matched multiple remote-tracking branches",
        );
        assert_eq!(
            SwitchError::BranchAlreadyExists("main".to_string()).to_string(),
            "a branch named 'main' already exists",
        );
        assert_eq!(
            SwitchError::InternalBranchBlocked("intent".to_string()).to_string(),
            "'intent' is a reserved branch name",
        );
        assert_eq!(
            SwitchError::DirtyUnstaged.to_string(),
            "unstaged changes, can't switch branch",
        );
        assert_eq!(
            SwitchError::DirtyUncommitted.to_string(),
            "uncommitted changes, can't switch branch",
        );
        assert_eq!(
            SwitchError::UntrackedOverwrite("scratch.txt".to_string()).to_string(),
            "untracked working tree file would be overwritten by switch: scratch.txt",
        );
    }

    #[test]
    fn branch_create_maps_checked_out_elsewhere_before_io_fallback() {
        let checked_out = CliError::from(SwitchError::BranchCreate {
            branch: "topic".to_string(),
            detail: repo_branch::BranchStoreError::CheckedOutElsewhere {
                name: "topic".to_string(),
                worktree: "wt1".to_string(),
            }
            .to_string(),
        });
        assert_eq!(
            checked_out.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(checked_out.message().contains("checked out at worktree"));

        let io = CliError::from(SwitchError::BranchCreate {
            branch: "topic".to_string(),
            detail: "database is locked".to_string(),
        });
        assert_eq!(io.stable_code(), StableErrorCode::IoWriteFailed);
    }

    #[test]
    fn previous_checkout_errors_pin_messages_and_codes() {
        let unavailable = CliError::from(previous_checkout_unavailable_error());
        assert_eq!(
            unavailable.message(),
            "no previous checkout target is available"
        );
        assert_eq!(unavailable.stable_code(), StableErrorCode::CliInvalidTarget);

        let read = CliError::from(previous_checkout_read_error("database is locked"));
        assert_eq!(
            read.message(),
            "failed to read the current worktree HEAD reflog: database is locked"
        );
        assert_eq!(read.stable_code(), StableErrorCode::IoReadFailed);

        let invalid = CliError::from(previous_checkout_invalid_error("malformed movement"));
        assert_eq!(
            invalid.message(),
            "the current worktree HEAD navigation record is invalid: malformed movement"
        );
        assert_eq!(invalid.stable_code(), StableErrorCode::RepoCorrupt);
    }

    #[test]
    fn previous_checkout_message_parser_is_strict() {
        assert_eq!(
            previous_checkout_source("moving from main to topic"),
            Some(("main", "topic")),
        );
        assert_eq!(
            previous_checkout_source("moving from 0123456 to main"),
            Some(("0123456", "main")),
        );
        assert_eq!(previous_checkout_source("moving from main"), None);
        assert_eq!(previous_checkout_source("moving from  to topic"), None);
        assert_eq!(previous_checkout_source("moving from main to "), None);
        assert_eq!(
            previous_checkout_source("commit: moving from main to topic"),
            None
        );

        let oid = "0123456789abcdef0123456789abcdef01234567";
        assert!(detached_source_matches_old_oid("0123456", oid));
        assert!(detached_source_matches_old_oid(oid, oid));
        assert!(!detached_source_matches_old_oid("012345g", oid));
        assert!(!detached_source_matches_old_oid("0123", "fedcba9876543210"));
    }

    #[test]
    /// Test parsing RestoreArgs from command-line style arguments
    fn test_parse_from() {
        let commit_id = crate::internal::object_format::parse_repo_oid(
            "0cb5eb6281e1c0df48a70716869686c694706189",
        )
        .unwrap();
        let restore_args = RestoreArgs::parse_from([
            "restore", // important, the first will be ignored
            "--worktree",
            "--staged",
            "--source",
            &commit_id.to_string(),
            "./",
        ]);
        println!("{restore_args:?}");
    }

    #[test]
    fn levenshtein_handles_basic_edge_cases() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(levenshtein("abc", ""), 3);
        assert_eq!(levenshtein("main", "main"), 0);
        assert_eq!(levenshtein("main", "maim"), 1);
        assert_eq!(levenshtein("feature", "featur"), 1);
    }

    #[tokio::test]
    async fn orphan_head_publish_failure_restores_index() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let libra_dir = workdir.join(".libra");
        std::fs::create_dir_all(&libra_dir).expect("create .libra");
        let index_path = libra_dir.join("index");

        // Build a non-empty index file and write a tracked file on disk.
        let mut index = Index::new();
        let tracked = workdir.join("first.t");
        std::fs::write(&tracked, b"hello orphan\n").expect("write tracked file");
        let hash = ObjectHash::from_bytes(&[0x11; 20]).expect("dummy oid");
        let entry = git_internal::internal::index::IndexEntry::new_from_blob(
            "first.t".to_string(),
            hash,
            13,
        );
        index.add(entry);
        index.save(&index_path).expect("save original index");
        let orig_bytes = std::fs::read(&index_path).expect("read original index bytes");

        let delete_targets = vec!["first.t".to_string()];
        let err = execute_orphan_clear_and_head_publish(
            workdir,
            &index_path,
            &delete_targets,
            Some(&orig_bytes),
            None,
            None,
            || async { Err(SwitchError::HeadUpdate("injected HEAD failure".to_string())) },
        )
        .await
        .expect_err("injected HEAD failure must return error");
        assert!(
            err.to_string().contains("injected HEAD failure"),
            "unexpected error: {err}"
        );

        let restored_bytes = std::fs::read(&index_path).expect("read restored index bytes");
        assert_eq!(
            restored_bytes, orig_bytes,
            "HEAD publish failure must restore original index bytes byte-for-byte"
        );
    }

    #[cfg(unix)]
    #[test]
    fn orphan_recovery_record_and_staging_use_restrictive_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let storage_dir = workdir.join(".libra");
        std::fs::create_dir_all(&storage_dir).expect("create .libra");

        // Pre-create both parent directories with relaxed 0o755 permissions to
        // verify they are tightened back to 0o700.
        let recovery_base = storage_dir.join(ORPHAN_RECOVERY_DIR_NAME);
        let staging_base = storage_dir.join(ORPHAN_STAGING_DIR_NAME);
        std::fs::create_dir_all(&recovery_base).expect("create recovery base");
        std::fs::create_dir_all(&staging_base).expect("create staging base");
        std::fs::set_permissions(&recovery_base, std::fs::Permissions::from_mode(0o755))
            .expect("set relaxed recovery base perms");
        std::fs::set_permissions(&staging_base, std::fs::Permissions::from_mode(0o755))
            .expect("set relaxed staging base perms");

        std::fs::write(workdir.join("secret.txt"), b"top-secret\n").expect("write secret.txt");
        let orig_index = b"DIRC-fake-index";
        let record = write_orphan_recovery_record(
            &storage_dir,
            workdir,
            &["secret.txt".to_string()],
            Some(orig_index),
            Some("main"),
            Some("0123456789abcdef0123456789abcdef01234567"),
        )
        .expect("write recovery record");

        let mode_of = |p: &std::path::Path| {
            std::fs::symlink_metadata(p)
                .expect("stat path")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(
            mode_of(&recovery_base),
            0o700,
            "orphan recovery base dir must be 0o700"
        );
        assert_eq!(
            mode_of(&record.dir),
            0o700,
            "orphan recovery run dir must be 0o700"
        );
        assert_eq!(
            mode_of(&record.dir.join("files")),
            0o700,
            "orphan recovery files dir must be 0o700"
        );
        assert_eq!(
            mode_of(&record.dir.join("staged")),
            0o700,
            "orphan recovery staged dir must be 0o700"
        );
        assert_eq!(
            mode_of(&record.dir.join("index.orig")),
            0o600,
            "index.orig snapshot must be 0o600"
        );
        assert_eq!(
            mode_of(&record.dir.join("files/0.bin")),
            0o600,
            "captured blob snapshot must be 0o600"
        );
        assert_eq!(
            mode_of(&record.dir.join("manifest.json")),
            0o600,
            "manifest.json must be 0o600"
        );

        let mut staging =
            CleanOrphanRollbackStaging::create(&storage_dir).expect("create clean orphan staging");
        assert_eq!(
            mode_of(&staging_base),
            0o700,
            "orphan staging base dir must be 0o700"
        );
        assert_eq!(
            mode_of(&staging.dir),
            0o700,
            "orphan staging run dir must be 0o700"
        );
        staging.cleanup();
        cleanup_orphan_artifact_dir(&record.dir, "orphan recovery");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(warning_tracker)]
    async fn orphan_cleanup_ignores_not_found_and_warns_on_removal_failure() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let storage_dir = workdir.join(".libra");
        std::fs::create_dir_all(&storage_dir).expect("create .libra");
        let index_path = storage_dir.join("index");

        assert!(
            remove_dir_all_ignoring_not_found(&storage_dir.join("does-not-exist")).is_ok(),
            "NotFound during cleanup must be treated as success"
        );

        // Skipping permission-denied test when running as uid 0 (root bypasses
        // directory mode 0o500).
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let mut index = Index::new();
        std::fs::write(workdir.join("secret.txt"), b"private-bytes\n").expect("write secret.txt");
        let hash = ObjectHash::from_bytes(&[0x22; 20]).expect("dummy oid");
        index.add(git_internal::internal::index::IndexEntry::new_from_blob(
            "secret.txt".to_string(),
            hash,
            14,
        ));
        index.save(&index_path).expect("save index");
        let orig_bytes = std::fs::read(&index_path).expect("read index");

        let delete_targets = vec!["secret.txt".to_string()];
        let record = write_orphan_recovery_record(
            &storage_dir,
            workdir,
            &delete_targets,
            Some(&orig_bytes),
            Some("main"),
            None,
        )
        .expect("write recovery record");
        let record_dir = record.dir.clone();
        let record_parent = record_dir.parent().expect("recovery parent").to_path_buf();

        crate::utils::output::reset_warning_tracker();
        let record_parent_for_hook = record_parent.clone();
        let res = execute_orphan_clear_and_head_publish(
            workdir,
            &index_path,
            &delete_targets,
            Some(&orig_bytes),
            None,
            Some(record),
            || async move {
                // Make the parent directory read-only so post-commit cleanup fails.
                std::fs::set_permissions(
                    &record_parent_for_hook,
                    std::fs::Permissions::from_mode(0o500),
                )
                .expect("chmod recovery parent 0o500");
                Ok(())
            },
        )
        .await;

        // Always restore directory permissions before assertions so tempdir cleanup succeeds.
        let _ = std::fs::set_permissions(&record_parent, std::fs::Permissions::from_mode(0o700));

        assert!(
            res.is_ok(),
            "post-commit cleanup failure must remain non-fatal after HEAD publish: {res:?}"
        );
        assert!(
            record_dir.exists(),
            "preserved recovery directory must still exist on disk when cleanup failed"
        );
        let warnings = crate::utils::output::pending_warning_messages();
        let record_dir_str = record_dir.display().to_string();
        assert!(
            warnings.iter().any(|w| w.contains(&record_dir_str)
                && w.contains("failed to remove orphan recovery directory")),
            "expected explicit warning naming preserved recovery directory '{record_dir_str}', got: {warnings:?}"
        );
        crate::utils::output::reset_warning_tracker();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_clear_refuses_toctou_symlink_ancestor_swap_for_delete_and_staging() {
        use std::os::unix::fs::symlink;

        for use_staging in [false, true] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let outside = tempfile::tempdir().expect("create outside tempdir");
            let workdir = tmp.path();
            let storage_dir = workdir.join(".libra");
            std::fs::create_dir_all(&storage_dir).expect("create .libra");
            let index_path = storage_dir.join("index");

            std::fs::write(workdir.join("a_first.txt"), b"first-bytes\n").expect("write a_first");
            std::fs::create_dir_all(workdir.join("sub")).expect("mkdir sub");
            std::fs::write(workdir.join("sub/victim.txt"), b"inside-victim\n")
                .expect("write inside victim");
            let outside_victim = outside.path().join("victim.txt");
            std::fs::write(&outside_victim, b"outside-secret\n").expect("write outside secret");

            let mut index = Index::new();
            let h1 = ObjectHash::from_bytes(&[0x31; 20]).expect("oid1");
            let h2 = ObjectHash::from_bytes(&[0x32; 20]).expect("oid2");
            index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "a_first.txt".to_string(),
                h1,
                12,
            ));
            index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "sub/victim.txt".to_string(),
                h2,
                14,
            ));
            index.save(&index_path).expect("save index");
            let orig_bytes = std::fs::read(&index_path).expect("read index");

            // Preflight succeeds while `sub` is a real directory.
            let delete_targets = collect_orphan_delete_targets(workdir, &index)
                .expect("preflight must succeed before swap");
            assert_eq!(delete_targets, vec!["a_first.txt", "sub/victim.txt"]);

            let (clean_staging, recovery_record) = if use_staging {
                (
                    Some(CleanOrphanRollbackStaging::create(&storage_dir).expect("create staging")),
                    None,
                )
            } else {
                (
                    None,
                    Some(
                        write_orphan_recovery_record(
                            &storage_dir,
                            workdir,
                            &delete_targets,
                            Some(&orig_bytes),
                            Some("main"),
                            None,
                        )
                        .expect("write recovery record"),
                    ),
                )
            };

            // Simulate TOCTOU swap: replace `workdir/sub` with a symlink pointing outside.
            std::fs::remove_dir_all(workdir.join("sub")).expect("remove real sub");
            symlink(outside.path(), workdir.join("sub")).expect("swap sub -> outside");

            let err = execute_orphan_clear_and_head_publish(
                workdir,
                &index_path,
                &delete_targets,
                Some(&orig_bytes),
                clean_staging,
                recovery_record,
                || async { Ok(()) },
            )
            .await
            .expect_err("symlink ancestor swap must be refused during deletion/staging");
            assert!(
                err.to_string().contains("symbolic link ancestor"),
                "use_staging={use_staging}: unexpected error: {err}"
            );
            assert_eq!(
                std::fs::read(&outside_victim).expect("read outside victim"),
                b"outside-secret\n",
                "use_staging={use_staging}: external file behind swapped symlink must not be deleted or moved"
            );
            assert_eq!(
                std::fs::read(workdir.join("a_first.txt")).expect("read rolled-back a_first.txt"),
                b"first-bytes\n",
                "use_staging={use_staging}: earlier deleted file must be rolled back"
            );
            assert_eq!(
                std::fs::read(&index_path).expect("read index"),
                orig_bytes,
                "use_staging={use_staging}: index must remain unchanged"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_rollback_refuses_swapped_symlink_ancestor() {
        use std::os::unix::fs::symlink;

        for use_staging in [false, true] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let outside = tempfile::tempdir().expect("create outside tempdir");
            let workdir = tmp.path();
            let storage_dir = workdir.join(".libra");
            std::fs::create_dir_all(&storage_dir).expect("create .libra");
            let index_path = storage_dir.join("index");

            std::fs::create_dir_all(workdir.join("sub")).expect("mkdir sub");
            std::fs::write(workdir.join("sub/first.txt"), b"inside-original\n")
                .expect("write inside original");
            let outside_file = outside.path().join("first.txt");
            std::fs::write(&outside_file, b"outside-untouched\n").expect("write outside untouched");

            let mut index = Index::new();
            let h1 = ObjectHash::from_bytes(&[0x41; 20]).expect("oid1");
            index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "sub/first.txt".to_string(),
                h1,
                16,
            ));
            index.save(&index_path).expect("save index");
            let orig_bytes = std::fs::read(&index_path).expect("read index");

            let delete_targets = vec!["sub/first.txt".to_string()];
            let (clean_staging, recovery_record) = if use_staging {
                (
                    Some(CleanOrphanRollbackStaging::create(&storage_dir).expect("create staging")),
                    None,
                )
            } else {
                (
                    None,
                    Some(
                        write_orphan_recovery_record(
                            &storage_dir,
                            workdir,
                            &delete_targets,
                            Some(&orig_bytes),
                            Some("main"),
                            None,
                        )
                        .expect("write recovery record"),
                    ),
                )
            };

            let sub_path = workdir.join("sub");
            let outside_dir = outside.path().to_path_buf();
            let err = execute_orphan_clear_and_head_publish(
                workdir,
                &index_path,
                &delete_targets,
                Some(&orig_bytes),
                clean_staging,
                recovery_record,
                || async move {
                    // `sub` was pruned empty after `sub/first.txt` was removed.
                    // Place a symlink pointing outside before HEAD publish fails so rollback runs.
                    symlink(&outside_dir, &sub_path).expect("plant symlink sub -> outside");
                    Err(SwitchError::HeadUpdate("injected HEAD failure".to_string()))
                },
            )
            .await
            .expect_err("HEAD publish failure with swapped rollback ancestor must fail");
            assert!(
                err.to_string().contains("worktree restore failed"),
                "use_staging={use_staging}: expected rollback refusal, got: {err}"
            );
            assert_eq!(
                std::fs::read(&outside_file).expect("read outside file"),
                b"outside-untouched\n",
                "use_staging={use_staging}: rollback must not write through swapped symlink ancestor"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn orphan_recovery_rejects_fifo_without_hanging() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let storage_dir = workdir.join(".libra");
        std::fs::create_dir_all(&storage_dir).expect("create .libra");

        let fifo_path = workdir.join("tracked.fifo");
        let c_fifo =
            std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("cstr fifo");
        // SAFETY: `c_fifo` is a valid NUL-terminated path for creating a FIFO.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo must succeed");

        let err = write_orphan_recovery_record(
            &storage_dir,
            workdir,
            &["tracked.fifo".to_string()],
            None,
            Some("main"),
            None,
        )
        .err()
        .expect("FIFO entry must be rejected immediately without hanging");
        let cli_err = CliError::from(err);
        assert_eq!(
            cli_err.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            cli_err.message().contains("non-regular"),
            "unexpected FIFO rejection message: {}",
            cli_err.message()
        );
        // Partial run directory must have been cleaned up.
        let base_dir = storage_dir.join("switch-orphan-recovery");
        let remaining: Vec<_> = std::fs::read_dir(&base_dir)
            .expect("read recovery base dir")
            .collect();
        assert!(
            remaining.is_empty(),
            "partial recovery dir must be cleaned up on FIFO rejection"
        );
    }

    #[test]
    fn orphan_recovery_enforces_byte_and_entry_caps_before_unbounded_reads() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let storage_dir = workdir.join(".libra");
        std::fs::create_dir_all(&storage_dir).expect("create .libra");

        // 1. Entry count cap enforced BEFORE reading or creating run_dir.
        let many: Vec<String> = (0..4).map(|i| format!("f{i}.txt")).collect();
        let err = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &many,
            None,
            None,
            None,
            1024,
            3,
            MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
        )
        .err()
        .expect("exceeding entry cap must fail");
        assert!(
            err.to_string().contains("exceeds the maximum of 3 entries"),
            "unexpected entry-cap error: {err}"
        );
        assert!(
            !storage_dir.join(ORPHAN_RECOVERY_DIR_NAME).exists(),
            "entry-cap rejection must happen before creating recovery directories"
        );

        // 2. Huge sparse file fails immediately on fstat size check without reading 1 GiB.
        let sparse_path = workdir.join("huge.bin");
        let sparse = std::fs::File::create(&sparse_path).expect("create sparse file");
        sparse
            .set_len(1024 * 1024 * 1024)
            .expect("set 1 GiB sparse length");
        drop(sparse);
        let err = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &["huge.bin".to_string()],
            None,
            None,
            None,
            256,
            100,
            MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
        )
        .err()
        .expect("1 GiB sparse file must be rejected before reading");
        assert!(
            err.to_string().contains("exceeded the 256-byte limit"),
            "unexpected byte-cap error: {err}"
        );

        // 3. Exact byte cap boundary (charging both manifest metadata and file payload):
        //    64 bytes at exact cap succeeds, 65 bytes at the same cap fails.
        let exact_path = workdir.join("exact.bin");
        std::fs::write(&exact_path, vec![b'a'; 64]).expect("write 64-byte file");
        #[cfg(unix)]
        let exact_mode = {
            use std::os::unix::fs::PermissionsExt;
            Some(
                std::fs::metadata(&exact_path)
                    .expect("stat exact.bin")
                    .permissions()
                    .mode(),
            )
        };
        #[cfg(not(unix))]
        let exact_mode = None;
        let expected_manifest_bytes = orphan_manifest_header_bytes(None, None, false)
            + orphan_entry_manifest_bytes_file("exact.bin", "0.bin", exact_mode, true);
        let exact_cap = expected_manifest_bytes + 64;
        let rec = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &["exact.bin".to_string()],
            None,
            None,
            None,
            exact_cap,
            100,
            MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
        )
        .expect("64-byte file at exact metadata+payload cap must succeed");
        let manifest_len = std::fs::metadata(rec.dir.join("manifest.json"))
            .expect("stat manifest.json")
            .len();
        assert_eq!(
            manifest_len, expected_manifest_bytes,
            "streamed compact manifest.json byte length must match upfront metadata accounting"
        );
        cleanup_orphan_artifact_dir(&rec.dir, "orphan recovery");

        std::fs::write(&exact_path, vec![b'b'; 65]).expect("write 65-byte file");
        let err = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &["exact.bin".to_string()],
            None,
            None,
            None,
            exact_cap,
            100,
            MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
        )
        .err()
        .expect("65-byte file at exact_cap must fail");
        assert!(
            err.to_string()
                .contains(&format!("exceeded the {exact_cap}-byte limit")),
            "unexpected over-cap error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_clear_refuses_concurrent_file_replacement_without_clobbering() {
        use std::{
            os::unix::fs::symlink,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };

        for use_staging in [false, true] {
            // Subcase A: tracked regular file replaced with a new inode between snapshot and unlink.
            {
                let tmp = tempfile::tempdir().expect("create tempdir");
                let workdir = tmp.path();
                let storage_dir = workdir.join(".libra");
                std::fs::create_dir_all(&storage_dir).expect("create .libra");
                let index_path = storage_dir.join("index");

                std::fs::write(workdir.join("a_first.txt"), b"first-original\n")
                    .expect("write a_first");
                std::fs::write(workdir.join("b_target.txt"), b"second-original\n")
                    .expect("write b_target");

                let mut index = Index::new();
                let h1 = ObjectHash::from_bytes(&[0x51; 20]).expect("oid1");
                let h2 = ObjectHash::from_bytes(&[0x52; 20]).expect("oid2");
                index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                    "a_first.txt".to_string(),
                    h1,
                    15,
                ));
                index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                    "b_target.txt".to_string(),
                    h2,
                    16,
                ));
                index.save(&index_path).expect("save index");
                let orig_bytes = std::fs::read(&index_path).expect("read index");

                let delete_targets = vec!["a_first.txt".to_string(), "b_target.txt".to_string()];
                let (clean_staging, recovery_record) = if use_staging {
                    (
                        Some(
                            CleanOrphanRollbackStaging::create_for_targets(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                            )
                            .expect("create staging with identities"),
                        ),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(
                            write_orphan_recovery_record(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                                Some(&orig_bytes),
                                Some("main"),
                                None,
                            )
                            .expect("write recovery record"),
                        ),
                    )
                };

                // Concurrent writer atomically replaces `b_target.txt` with a brand-new inode.
                let replacement_tmp = workdir.join(".concurrent-replace.tmp");
                std::fs::write(&replacement_tmp, b"concurrent-replacement-payload\n")
                    .expect("write replacement tmp");
                std::fs::rename(&replacement_tmp, workdir.join("b_target.txt"))
                    .expect("atomic replace b_target.txt");

                let head_called = Arc::new(AtomicBool::new(false));
                let head_called_clone = Arc::clone(&head_called);
                let err = execute_orphan_clear_and_head_publish(
                    workdir,
                    &index_path,
                    &delete_targets,
                    Some(&orig_bytes),
                    clean_staging,
                    recovery_record,
                    || async move {
                        head_called_clone.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                )
                .await
                .expect_err("concurrent file replacement must fail closed");
                assert!(
                    !head_called.load(Ordering::SeqCst),
                    "use_staging={use_staging}: HEAD publish must not run after concurrent replacement"
                );
                let cli_err = CliError::from(err);
                assert_eq!(
                    cli_err.stable_code(),
                    StableErrorCode::ConflictOperationBlocked,
                    "use_staging={use_staging}: unexpected error code for message: {}",
                    cli_err.message()
                );
                assert_eq!(
                    std::fs::read(workdir.join("b_target.txt"))
                        .expect("read concurrent replacement"),
                    b"concurrent-replacement-payload\n",
                    "use_staging={use_staging}: concurrent replacement must neither be deleted nor overwritten"
                );
                assert_eq!(
                    std::fs::read(workdir.join("a_first.txt")).expect("read rolled-back a_first"),
                    b"first-original\n",
                    "use_staging={use_staging}: earlier removed file must be rolled back"
                );
                assert_eq!(
                    std::fs::read(&index_path).expect("read index"),
                    orig_bytes,
                    "use_staging={use_staging}: index must remain untouched"
                );
            }

            // Subcase B: path that was missing during snapshot is concurrently created before unlink.
            {
                let tmp = tempfile::tempdir().expect("create tempdir");
                let workdir = tmp.path();
                let storage_dir = workdir.join(".libra");
                std::fs::create_dir_all(&storage_dir).expect("create .libra");
                let index_path = storage_dir.join("index");

                std::fs::write(workdir.join("a_first.txt"), b"first-bytes\n")
                    .expect("write a_first");
                let orig_bytes = b"DIRC-orig".to_vec();
                std::fs::write(&index_path, &orig_bytes).expect("write index");

                let delete_targets = vec!["a_first.txt".to_string(), "b_missing.txt".to_string()];
                let (clean_staging, recovery_record) = if use_staging {
                    (
                        Some(
                            CleanOrphanRollbackStaging::create_for_targets(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                            )
                            .expect("create staging"),
                        ),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(
                            write_orphan_recovery_record(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                                Some(&orig_bytes),
                                Some("main"),
                                None,
                            )
                            .expect("write recovery record"),
                        ),
                    )
                };

                // Concurrent writer creates `b_missing.txt` after snapshot recorded it as Missing.
                std::fs::write(workdir.join("b_missing.txt"), b"newly-created-concurrent\n")
                    .expect("create b_missing.txt concurrently");

                let err = execute_orphan_clear_and_head_publish(
                    workdir,
                    &index_path,
                    &delete_targets,
                    Some(&orig_bytes),
                    clean_staging,
                    recovery_record,
                    || async { Ok(()) },
                )
                .await
                .expect_err("concurrent creation at Missing path must fail closed");
                assert_eq!(
                    CliError::from(err).stable_code(),
                    StableErrorCode::ConflictOperationBlocked
                );
                assert_eq!(
                    std::fs::read(workdir.join("b_missing.txt"))
                        .expect("read concurrently created file"),
                    b"newly-created-concurrent\n",
                    "use_staging={use_staging}: concurrently created file must not be unlinked"
                );
                assert_eq!(
                    std::fs::read(workdir.join("a_first.txt")).expect("read rolled-back a_first"),
                    b"first-bytes\n",
                    "use_staging={use_staging}: earlier removed file must be rolled back"
                );
            }

            // Subcase C: tracked symlink replaced with a different symlink before unlink.
            {
                let tmp = tempfile::tempdir().expect("create tempdir");
                let workdir = tmp.path();
                let storage_dir = workdir.join(".libra");
                std::fs::create_dir_all(&storage_dir).expect("create .libra");
                let index_path = storage_dir.join("index");

                std::fs::write(workdir.join("a_first.txt"), b"first-bytes\n")
                    .expect("write a_first");
                symlink("old-target", workdir.join("b_link")).expect("create initial symlink");
                let orig_bytes = b"DIRC-orig".to_vec();
                std::fs::write(&index_path, &orig_bytes).expect("write index");

                let delete_targets = vec!["a_first.txt".to_string(), "b_link".to_string()];
                let (clean_staging, recovery_record) = if use_staging {
                    (
                        Some(
                            CleanOrphanRollbackStaging::create_for_targets(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                            )
                            .expect("create staging"),
                        ),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(
                            write_orphan_recovery_record(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                                Some(&orig_bytes),
                                Some("main"),
                                None,
                            )
                            .expect("write recovery record"),
                        ),
                    )
                };

                std::fs::remove_file(workdir.join("b_link")).expect("remove old symlink");
                symlink("new-concurrent-target", workdir.join("b_link"))
                    .expect("create replacement symlink");

                let err = execute_orphan_clear_and_head_publish(
                    workdir,
                    &index_path,
                    &delete_targets,
                    Some(&orig_bytes),
                    clean_staging,
                    recovery_record,
                    || async { Ok(()) },
                )
                .await
                .expect_err("concurrent symlink replacement must fail closed");
                assert_eq!(
                    CliError::from(err).stable_code(),
                    StableErrorCode::ConflictOperationBlocked
                );
                assert_eq!(
                    std::fs::read_link(workdir.join("b_link")).expect("read replacement symlink"),
                    std::path::PathBuf::from("new-concurrent-target"),
                    "use_staging={use_staging}: concurrent symlink replacement must not be unlinked or overwritten"
                );
                assert_eq!(
                    std::fs::read(workdir.join("a_first.txt")).expect("read rolled-back a_first"),
                    b"first-bytes\n",
                    "use_staging={use_staging}: earlier removed file must be rolled back"
                );
            }

            // Subcase D: tracked regular file modified in-place (same inode, changed size)
            // between snapshot and unlink.
            {
                let tmp = tempfile::tempdir().expect("create tempdir");
                let workdir = tmp.path();
                let storage_dir = workdir.join(".libra");
                std::fs::create_dir_all(&storage_dir).expect("create .libra");
                let index_path = storage_dir.join("index");

                std::fs::write(workdir.join("a_first.txt"), b"first-bytes\n")
                    .expect("write a_first");
                std::fs::write(workdir.join("b_inplace.txt"), b"short\n").expect("write b_inplace");
                let orig_bytes = b"DIRC-orig".to_vec();
                std::fs::write(&index_path, &orig_bytes).expect("write index");

                let delete_targets = vec!["a_first.txt".to_string(), "b_inplace.txt".to_string()];
                let (clean_staging, recovery_record) = if use_staging {
                    (
                        Some(
                            CleanOrphanRollbackStaging::create_for_targets(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                            )
                            .expect("create staging"),
                        ),
                        None,
                    )
                } else {
                    (
                        None,
                        Some(
                            write_orphan_recovery_record(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                                Some(&orig_bytes),
                                Some("main"),
                                None,
                            )
                            .expect("write recovery record"),
                        ),
                    )
                };

                // In-place overwrite keeping the same inode while changing content length.
                std::fs::write(
                    workdir.join("b_inplace.txt"),
                    b"in-place-concurrent-modification-longer\n",
                )
                .expect("modify b_inplace in place");

                let err = execute_orphan_clear_and_head_publish(
                    workdir,
                    &index_path,
                    &delete_targets,
                    Some(&orig_bytes),
                    clean_staging,
                    recovery_record,
                    || async { Ok(()) },
                )
                .await
                .expect_err("in-place concurrent file modification must fail closed");
                assert_eq!(
                    CliError::from(err).stable_code(),
                    StableErrorCode::ConflictOperationBlocked
                );
                assert_eq!(
                    std::fs::read(workdir.join("b_inplace.txt")).expect("read b_inplace"),
                    b"in-place-concurrent-modification-longer\n",
                    "use_staging={use_staging}: in-place concurrent modification must not be deleted or overwritten"
                );
                assert_eq!(
                    std::fs::read(workdir.join("a_first.txt")).expect("read rolled-back a_first"),
                    b"first-bytes\n",
                    "use_staging={use_staging}: earlier removed file must be rolled back"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_rollback_refuses_to_clobber_concurrently_created_file() {
        for mode in ["dirty_staged", "dirty_blob_fallback", "clean_staging"] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let workdir = tmp.path();
            let storage_dir = workdir.join(".libra");
            std::fs::create_dir_all(&storage_dir).expect("create .libra");
            let index_path = storage_dir.join("index");

            std::fs::write(workdir.join("a_keep.txt"), b"original-a\n").expect("write a_keep");
            std::fs::write(workdir.join("b_raced.txt"), b"original-b\n").expect("write b_raced");

            let mut index = Index::new();
            let h1 = ObjectHash::from_bytes(&[0x61; 20]).expect("oid1");
            let h2 = ObjectHash::from_bytes(&[0x62; 20]).expect("oid2");
            index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "a_keep.txt".to_string(),
                h1,
                11,
            ));
            index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "b_raced.txt".to_string(),
                h2,
                11,
            ));
            index.save(&index_path).expect("save index");
            let orig_bytes = std::fs::read(&index_path).expect("read index");

            let delete_targets = vec!["a_keep.txt".to_string(), "b_raced.txt".to_string()];
            let (clean_staging, recovery_record, artifact_dir) = match mode {
                "clean_staging" => {
                    let staging = CleanOrphanRollbackStaging::create_for_targets(
                        &storage_dir,
                        workdir,
                        &delete_targets,
                    )
                    .expect("create staging");
                    let dir = staging.dir.clone();
                    (Some(staging), None, dir)
                }
                "dirty_staged" => {
                    let record = write_orphan_recovery_record(
                        &storage_dir,
                        workdir,
                        &delete_targets,
                        Some(&orig_bytes),
                        Some("main"),
                        None,
                    )
                    .expect("write recovery record");
                    let dir = record.dir.clone();
                    (None, Some(record), dir)
                }
                "dirty_blob_fallback" => {
                    let mut record = write_orphan_recovery_record(
                        &storage_dir,
                        workdir,
                        &delete_targets,
                        Some(&orig_bytes),
                        Some("main"),
                        None,
                    )
                    .expect("write recovery record");
                    // Simulate EXDEV / non-staged unlink so rollback restores from `files/{idx}.bin`.
                    record.staged_dir_fd = None;
                    let dir = record.dir.clone();
                    (None, Some(record), dir)
                }
                _ => unreachable!(),
            };

            let raced_path = workdir.join("b_raced.txt");
            let err = execute_orphan_clear_and_head_publish(
                workdir,
                &index_path,
                &delete_targets,
                Some(&orig_bytes),
                clean_staging,
                recovery_record,
                || async move {
                    // Both files have been removed. A concurrent writer creates a new `b_raced.txt`
                    // right before HEAD publish fails and triggers rollback.
                    assert!(
                        !raced_path.exists(),
                        "mode={mode}: b_raced.txt should have been removed before HEAD publish"
                    );
                    std::fs::write(&raced_path, b"concurrent-new-owner\n")
                        .expect("create concurrent file at b_raced.txt");
                    Err(SwitchError::HeadUpdate("injected HEAD failure".to_string()))
                },
            )
            .await
            .expect_err("rollback conflict must surface an error");
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("worktree restore failed")
                    && err_msg.contains("refusing to overwrite concurrently created"),
                "mode={mode}: expected explicit non-clobber rollback conflict error, got: {err_msg}"
            );
            assert_eq!(
                std::fs::read(workdir.join("b_raced.txt")).expect("read b_raced.txt"),
                b"concurrent-new-owner\n",
                "mode={mode}: rollback must NEVER clobber a concurrently created worktree file"
            );
            assert_eq!(
                std::fs::read(workdir.join("a_keep.txt")).expect("read restored a_keep.txt"),
                b"original-a\n",
                "mode={mode}: non-conflicting removed files must still be restored during rollback"
            );
            assert_eq!(
                std::fs::read(&index_path).expect("read restored index"),
                orig_bytes,
                "mode={mode}: original index bytes must be restored"
            );
            assert!(
                artifact_dir.exists(),
                "mode={mode}: recovery/staging dir must be preserved when rollback refused to clobber a concurrent file"
            );
            cleanup_orphan_artifact_dir(&artifact_dir, "test artifact");
        }

        // Also verify symlink rollback refuses to clobber a concurrently created regular file.
        {
            use std::os::unix::fs::symlink;

            let tmp = tempfile::tempdir().expect("create tempdir");
            let workdir = tmp.path();
            let storage_dir = workdir.join(".libra");
            std::fs::create_dir_all(&storage_dir).expect("create .libra");
            let index_path = storage_dir.join("index");

            symlink("orig-target", workdir.join("raced_link")).expect("create raced_link");
            let orig_bytes = b"DIRC-orig".to_vec();
            std::fs::write(&index_path, &orig_bytes).expect("write index");

            let delete_targets = vec!["raced_link".to_string()];
            let mut record = write_orphan_recovery_record(
                &storage_dir,
                workdir,
                &delete_targets,
                Some(&orig_bytes),
                Some("main"),
                None,
            )
            .expect("write recovery record");
            record.staged_dir_fd = None;
            let artifact_dir = record.dir.clone();

            let raced_link = workdir.join("raced_link");
            let err = execute_orphan_clear_and_head_publish(
                workdir,
                &index_path,
                &delete_targets,
                Some(&orig_bytes),
                None,
                Some(record),
                || async move {
                    std::fs::write(&raced_link, b"concurrent-regular-file\n")
                        .expect("create concurrent file at raced_link");
                    Err(SwitchError::HeadUpdate("injected HEAD failure".to_string()))
                },
            )
            .await
            .expect_err("symlink rollback conflict must fail");
            assert!(
                err.to_string()
                    .contains("refusing to overwrite concurrently created"),
                "expected non-clobber error for symlink rollback, got: {err}"
            );
            assert_eq!(
                std::fs::read(workdir.join("raced_link")).expect("read concurrent file"),
                b"concurrent-regular-file\n",
                "symlink rollback must never clobber a concurrently created file"
            );
            assert!(
                artifact_dir.exists(),
                "recovery dir must be preserved when symlink rollback refuses to clobber"
            );
            cleanup_orphan_artifact_dir(&artifact_dir, "test artifact");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn orphan_rollback_preserves_non_utf8_symlink_target_bytes() {
        use std::{
            ffi::OsStr,
            os::{
                fd::AsRawFd,
                unix::{ffi::OsStrExt, fs::symlink},
            },
        };

        let raw_target: &[u8] = b"target/\xff\xfe/link";
        let os_target = OsStr::from_bytes(raw_target);

        for mode in [
            "dirty_blob_fallback",
            "dirty_staged",
            "clean_staging",
            "clean_exdev_symlink",
        ] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            let workdir = tmp.path();
            let storage_dir = workdir.join(".libra");
            std::fs::create_dir_all(&storage_dir).expect("create .libra");
            let index_path = storage_dir.join("index");

            let link_path = workdir.join("weird_link");
            symlink(os_target, &link_path).expect("create non-UTF-8 symlink");
            let orig_bytes = b"DIRC-orig-index".to_vec();
            std::fs::write(&index_path, &orig_bytes).expect("write orig index");

            if mode == "clean_exdev_symlink" {
                // Directly verify CleanOrphanRollbackStaging's EXDEV Symlink variant restores
                // raw non-UTF-8 bytes without lossy UTF-8 conversion.
                let mut staging =
                    CleanOrphanRollbackStaging::create(&storage_dir).expect("create staging");
                std::fs::remove_file(&link_path).expect("unlink weird_link");
                staging.moved.push((
                    "weird_link".to_string(),
                    CleanStagedKind::Symlink {
                        target_bytes: raw_target.to_vec(),
                    },
                ));
                staging
                    .restore_all(workdir)
                    .expect("EXDEV symlink restore must succeed");
                staging.cleanup();
            } else {
                let delete_targets = vec!["weird_link".to_string()];
                let (clean_staging, recovery_record) = match mode {
                    "clean_staging" => (
                        Some(
                            CleanOrphanRollbackStaging::create_for_targets(
                                &storage_dir,
                                workdir,
                                &delete_targets,
                            )
                            .expect("create staging"),
                        ),
                        None,
                    ),
                    "dirty_staged" | "dirty_blob_fallback" => {
                        let mut record = write_orphan_recovery_record(
                            &storage_dir,
                            workdir,
                            &delete_targets,
                            Some(&orig_bytes),
                            Some("main"),
                            None,
                        )
                        .expect("write recovery record");

                        // Verify persisted manifest.json encodes exact raw target_bytes losslessly.
                        let manifest_raw = std::fs::read(record.dir.join("manifest.json"))
                            .expect("read manifest.json");
                        let manifest: OrphanRecoveryManifest =
                            serde_json::from_slice(&manifest_raw)
                                .expect("deserialize manifest.json");
                        assert_eq!(
                            manifest.entries,
                            vec![OrphanCapturedEntry {
                                path: "weird_link".to_string(),
                                kind: OrphanCapturedEntryKind::Symlink {
                                    target_bytes: raw_target.to_vec(),
                                },
                            }],
                            "mode={mode}: manifest.json must persist raw non-UTF-8 symlink target bytes losslessly"
                        );

                        if mode == "dirty_blob_fallback" {
                            // Force rollback to reconstruct the symlink from `OrphanCapturedEntryKind::Symlink { target_bytes }`
                            // via `symlinkat` rather than renaming from `staged/`.
                            record.staged_dir_fd = None;
                        }
                        (None, Some(record))
                    }
                    _ => unreachable!(),
                };

                let err = execute_orphan_clear_and_head_publish(
                    workdir,
                    &index_path,
                    &delete_targets,
                    Some(&orig_bytes),
                    clean_staging,
                    recovery_record,
                    || async { Err(SwitchError::HeadUpdate("injected HEAD failure".to_string())) },
                )
                .await
                .expect_err("injected HEAD failure must return error");
                assert!(
                    err.to_string().contains("injected HEAD failure"),
                    "mode={mode}: unexpected error: {err}"
                );
            }

            let root_fd = crate::utils::beneath::open_root(workdir).expect("open workdir root");
            let restored_bytes = orphan_unix::readlinkat_bytes(root_fd.as_raw_fd(), c"weird_link")
                .expect("readlinkat restored weird_link");
            assert_eq!(
                restored_bytes, raw_target,
                "mode={mode}: restored symlink target bytes must match non-UTF-8 bytes verbatim"
            );
        }
    }

    #[test]
    fn orphan_recovery_manifest_metadata_budget_rejects_long_paths_fail_closed() {
        use std::io::Write;

        let tmp = tempfile::tempdir().expect("create tempdir");
        let workdir = tmp.path();
        let storage_dir = workdir.join(".libra");
        std::fs::create_dir_all(&storage_dir).expect("create .libra");

        // Create several empty tracked files with long paths (0 payload bytes, large metadata).
        let long_dir = format!("{}/{}", "a".repeat(80), "b".repeat(80));
        std::fs::create_dir_all(workdir.join(&long_dir)).expect("create long nested dir");
        let mut delete_targets = Vec::new();
        for i in 0..8 {
            let rel = format!("{long_dir}/file_{i:02}_{}.txt", "c".repeat(40));
            std::fs::write(workdir.join(&rel), b"").expect("write empty long-path file");
            delete_targets.push(rel);
        }

        // 1. Tight `max_manifest_bytes` rejects long-path manifest fail-closed with generous `max_bytes`.
        let err = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &delete_targets,
            None,
            Some("main"),
            None,
            1024 * 1024,
            MAX_ORPHAN_RECOVERY_ENTRIES,
            512,
        )
        .err()
        .expect("long-path manifest exceeding max_manifest_bytes must fail closed");
        let cli_err = CliError::from(err);
        assert_eq!(
            cli_err.stable_code(),
            StableErrorCode::ConflictOperationBlocked,
            "unexpected stable code for manifest budget error: {}",
            cli_err.message()
        );
        assert!(
            cli_err
                .message()
                .contains("orphan recovery manifest exceeded the 512-byte limit"),
            "unexpected manifest-cap error message: {}",
            cli_err.message()
        );

        // Partial run dir must have been cleaned up and all worktree files must remain intact.
        let base_dir = storage_dir.join(ORPHAN_RECOVERY_DIR_NAME);
        if base_dir.exists() {
            let remaining: Vec<_> = std::fs::read_dir(&base_dir)
                .expect("read recovery base dir")
                .collect();
            assert!(
                remaining.is_empty(),
                "partial recovery run dir must be cleaned up after manifest budget rejection"
            );
        }
        for rel in &delete_targets {
            assert!(
                workdir.join(rel).exists(),
                "worktree file '{rel}' must remain untouched after manifest budget rejection"
            );
        }

        // 2. Metadata bytes are also charged against `max_bytes` even when file payloads are 0 bytes.
        let err = write_orphan_recovery_record_with_limits(
            &storage_dir,
            workdir,
            &delete_targets,
            None,
            Some("main"),
            None,
            512,
            MAX_ORPHAN_RECOVERY_ENTRIES,
            MAX_ORPHAN_RECOVERY_MANIFEST_BYTES,
        )
        .err()
        .expect("long-path metadata exceeding max_bytes must fail closed");
        assert!(
            err.to_string().contains("exceeded the 512-byte limit"),
            "unexpected total-byte-cap error for metadata-only entries: {err}"
        );

        // 3. Verify `BoundedCountingWriter` independently hard-caps streamed output.
        let mut sink = Vec::new();
        let mut bounded = BoundedCountingWriter::new(&mut sink, 10);
        bounded.write_all(b"1234567890").expect("exact limit write");
        let err = bounded
            .write_all(b"x")
            .expect_err("write past BoundedCountingWriter limit must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(sink, b"1234567890");
    }

    #[test]
    fn csr2_13_custom_fetch_refspec_forward_and_reverse_mapping() {
        // Default fallback when no fetch refspecs are configured.
        assert_eq!(
            map_remote_head_through_fetch_refspecs("origin", "main", &[]),
            vec!["refs/remotes/origin/main".to_string()]
        );

        // Custom remote prefix (`+refs/heads/*:refs/remotes/other_b/*`, TC-0411).
        let specs_b = vec!["+refs/heads/*:refs/remotes/other_b/*".to_string()];
        assert_eq!(
            map_remote_head_through_fetch_refspecs("repo_b", "baz", &specs_b),
            vec!["refs/remotes/other_b/baz".to_string()]
        );
        assert_eq!(
            reverse_map_tracking_ref_through_fetch_refspecs("refs/remotes/other_b/baz", &specs_b),
            Some("baz".to_string())
        );

        // Nested custom remote prefix (`+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*`, TC-0416).
        let specs_c = vec!["+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*".to_string()];
        assert_eq!(
            map_remote_head_through_fetch_refspecs("repo_c", "spam", &specs_c),
            vec!["refs/remotes/extra_dir/repo_c/extra_dir/spam".to_string()]
        );
        assert_eq!(
            reverse_map_tracking_ref_through_fetch_refspecs(
                "refs/remotes/extra_dir/repo_c/extra_dir/spam",
                &specs_c
            ),
            Some("spam".to_string())
        );

        // Non-`refs/remotes` custom namespace (`+refs/heads/*:refs/repo_d/*`, TC-0417).
        let specs_d = vec!["+refs/heads/*:refs/repo_d/*".to_string()];
        assert_eq!(
            map_remote_head_through_fetch_refspecs("repo_d", "eggs", &specs_d),
            vec!["refs/repo_d/eggs".to_string()]
        );
        assert_eq!(
            reverse_map_tracking_ref_through_fetch_refspecs("refs/repo_d/eggs", &specs_d),
            Some("eggs".to_string())
        );

        // Negative refspec (`^refs/heads/secret`) excludes matching branches in both directions.
        let specs_neg = vec![
            "+refs/heads/*:refs/remotes/other_b/*".to_string(),
            "^refs/heads/secret".to_string(),
        ];
        assert!(map_remote_head_through_fetch_refspecs("repo_b", "secret", &specs_neg).is_empty());
        assert_eq!(
            reverse_map_tracking_ref_through_fetch_refspecs(
                "refs/remotes/other_b/secret",
                &specs_neg
            ),
            None
        );
        assert_eq!(
            map_remote_head_through_fetch_refspecs("repo_b", "public", &specs_neg),
            vec!["refs/remotes/other_b/public".to_string()]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn csr2_13_switch_track_options_direct_inherit_and_no_track_tc2819() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _guard = crate::utils::test::ChangeDirGuard::new(tmp.path());
        crate::command::init::init(crate::command::init::InitArgs::parse_from([
            "init",
            "-q",
            "--initial-branch=main",
        ]))
        .await
        .expect("init repo");

        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        std::fs::write(tmp.path().join("a.txt"), "hello\n").expect("write a.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::parse_from(["add", "a.txt"]),
            &OutputConfig::default(),
        )
        .await
        .expect("add a.txt");
        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs::try_parse_from([
                "commit",
                "-m",
                "init",
                "--no-verify",
            ])
            .expect("parse commit args"),
            &OutputConfig::default(),
        )
        .await
        .expect("initial commit");

        let head_oid = Head::current_commit().await.expect("HEAD commit");
        ConfigKv::set("remote.origin.url", "/nonexistent", false)
            .await
            .expect("set remote url");
        ConfigKv::set(
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
            false,
        )
        .await
        .expect("set remote fetch");
        Branch::update_branch("main", &head_oid.to_string(), Some("origin"))
            .await
            .expect("seed refs/remotes/origin/main");

        // Configure `main` to track `origin/main`.
        ConfigKv::set("branch.main.remote", "origin", false)
            .await
            .expect("set branch.main.remote");
        ConfigKv::set("branch.main.merge", "refs/heads/main", false)
            .await
            .expect("set branch.main.merge");

        let mk_args =
            |create: Option<&str>, force_create: Option<&str>, branch: Option<&str>| SwitchArgs {
                branch: branch.map(ToString::to_string),
                create: create.map(ToString::to_string),
                force_create: force_create.map(ToString::to_string),
                orphan: None,
                detach: false,
                force: false,
                track: None,
                no_track: false,
                guess: false,
                no_guess: false,
                no_progress: false,
                ignore_other_worktrees: false,
            };

        // 1. `--track=inherit` on `switch -c child-inherit main` copies `origin` + `refs/heads/main`.
        execute_safe_with_track_options(
            mk_args(Some("child-inherit"), None, Some("main")),
            SwitchTrackOptions {
                track: Some(branch::BranchTrackMode::Inherit),
                no_track: false,
            },
            &OutputConfig::default(),
        )
        .await
        .expect("switch -c --track=inherit");
        assert_eq!(
            ConfigKv::get("branch.child-inherit.remote")
                .await
                .expect("get remote")
                .map(|e| e.value),
            Some("origin".to_string())
        );
        assert_eq!(
            ConfigKv::get("branch.child-inherit.merge")
                .await
                .expect("get merge")
                .map(|e| e.value),
            Some("refs/heads/main".to_string())
        );

        // 2. `--track=direct` on `switch -c child-direct main` sets `.` + `refs/heads/main`.
        execute_safe_with_track_options(
            mk_args(Some("child-direct"), None, Some("main")),
            SwitchTrackOptions {
                track: Some(branch::BranchTrackMode::Direct),
                no_track: false,
            },
            &OutputConfig::default(),
        )
        .await
        .expect("switch -c --track=direct");
        assert_eq!(
            ConfigKv::get("branch.child-direct.remote")
                .await
                .expect("get direct remote")
                .map(|e| e.value),
            Some(".".to_string())
        );
        assert_eq!(
            ConfigKv::get("branch.child-direct.merge")
                .await
                .expect("get direct merge")
                .map(|e| e.value),
            Some("refs/heads/main".to_string())
        );

        // 3. `--no-track` suppresses upstream even when `branch.autoSetupMerge=inherit`.
        ConfigKv::set("branch.autoSetupMerge", "inherit", false)
            .await
            .expect("set autoSetupMerge=inherit");
        execute_safe_with_track_options(
            mk_args(Some("child-notrack"), None, Some("main")),
            SwitchTrackOptions {
                track: None,
                no_track: true,
            },
            &OutputConfig::default(),
        )
        .await
        .expect("switch -c --no-track");
        assert_eq!(
            ConfigKv::get("branch.child-notrack.remote")
                .await
                .expect("get notrack remote"),
            None
        );

        // 4. Switch back to `main`, then `switch -C child-notrack --track=inherit main`
        //    resets `child-notrack` and inherits `origin` + `refs/heads/main`.
        execute_safe_with_track_options(
            mk_args(None, None, Some("main")),
            SwitchTrackOptions::default(),
            &OutputConfig::default(),
        )
        .await
        .expect("switch back to main");
        execute_safe_with_track_options(
            mk_args(None, Some("child-notrack"), Some("main")),
            SwitchTrackOptions {
                track: Some(branch::BranchTrackMode::Inherit),
                no_track: false,
            },
            &OutputConfig::default(),
        )
        .await
        .expect("switch -C --track=inherit");
        assert_eq!(
            ConfigKv::get("branch.child-notrack.remote")
                .await
                .expect("get reset remote")
                .map(|e| e.value),
            Some("origin".to_string())
        );
        assert_eq!(
            ConfigKv::get("branch.child-notrack.merge")
                .await
                .expect("get reset merge")
                .map(|e| e.value),
            Some("refs/heads/main".to_string())
        );
    }
}
