//! Switch command to change branches safely, validating clean state, handling creation, and delegating checkout behavior to restore logic.

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::index::Index};
use serde::Serialize;

use super::{
    branch, reset,
    restore::{self, RestoreArgs},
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
        output::{OutputConfig, emit_json_data},
        path,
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
        long,
        conflicts_with_all = ["create", "detach"],
        help = "Set upstream tracking when switching to remote branch"
    )]
    pub track: bool,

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
            // §C.13: `switch -C` deletes and recreates, so a branch another
            // worktree holds surfaces HERE. It is a conflict, not an I/O
            // fault — the delete did not fail, it was refused.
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
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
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
    if repo_branch::is_locked_branch(new_branch_name) {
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
struct ResolvedTrackedRemoteTarget {
    remote: String,
    remote_branch: String,
    commit: ObjectHash,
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
        && let Some(tracked) = find_guess_target(branch_name).await?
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

/// Find the unique remote-tracking branch that a bare `branch_name` should DWIM
/// into. Returns `Ok(None)` when no remote carries the name, the matching target
/// when exactly one does (or `checkout.defaultRemote` resolves a tie), and
/// [`SwitchError::AmbiguousGuessRemote`] when multiple remotes match with no
/// disambiguating default.
async fn find_guess_target(
    branch_name: &str,
) -> Result<Option<ResolvedTrackedRemoteTarget>, SwitchError> {
    let remotes = ConfigKv::all_remote_configs().await.map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!("failed to read remote configuration: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        )
    })?;

    let mut matches: Vec<(String, ObjectHash)> = Vec::new();
    for remote in &remotes {
        if let Some(commit) = find_remote_tracking_commit(&remote.name, branch_name).await? {
            matches.push((remote.name.clone(), commit));
        }
    }

    if matches.is_empty() {
        return Ok(None);
    }
    if matches.len() == 1 {
        let (remote, commit) = matches.swap_remove(0);
        return Ok(Some(ResolvedTrackedRemoteTarget {
            remote,
            remote_branch: branch_name.to_string(),
            commit,
        }));
    }

    // More than one remote carries the name: honour `checkout.defaultRemote`.
    if let Some(default_remote) = read_checkout_default_remote().await?
        && let Some(position) = matches
            .iter()
            .position(|(remote, _)| remote == &default_remote)
    {
        let (remote, commit) = matches.swap_remove(position);
        return Ok(Some(ResolvedTrackedRemoteTarget {
            remote,
            remote_branch: branch_name.to_string(),
            commit,
        }));
    }

    let mut remotes: Vec<String> = matches.into_iter().map(|(remote, _)| remote).collect();
    remotes.sort();
    Err(SwitchError::AmbiguousGuessRemote {
        branch: branch_name.to_string(),
        remotes,
    })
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
    let (remote_name, remote_branch_name) = parse_remote_switch_target(target)?;

    if is_internal_switch_target(&remote_branch_name) {
        return Err(SwitchError::InternalBranchBlocked(remote_branch_name));
    }

    let commit = find_remote_tracking_commit(&remote_name, &remote_branch_name)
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
        commit,
    })
}

/// Resolve the commit a `<remote>/<branch>` remote-tracking ref points at,
/// trying the stored `refs/remotes/<remote>/<branch>` name (with and without a
/// remote scope) and the bare short name under the remote. Returns `Ok(None)`
/// when the remote has no such tracking branch.
async fn find_remote_tracking_commit(
    remote_name: &str,
    remote_branch_name: &str,
) -> Result<Option<ObjectHash>, SwitchError> {
    let remote_tracking_ref = format!("refs/remotes/{remote_name}/{remote_branch_name}");
    if let Some(branch) = Branch::find_branch_result(&remote_tracking_ref, Some(remote_name))
        .await
        .map_err(map_branch_store_error)?
    {
        return Ok(Some(branch.commit));
    }
    if let Some(branch) = Branch::find_branch_result(&remote_tracking_ref, None)
        .await
        .map_err(map_branch_store_error)?
    {
        return Ok(Some(branch.commit));
    }
    if let Some(branch) = Branch::find_branch_result(remote_branch_name, Some(remote_name))
        .await
        .map_err(map_branch_store_error)?
    {
        return Ok(Some(branch.commit));
    }
    Ok(None)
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

    let mut index = Index::new();
    reset::rebuild_index_from_tree(&tree, &mut index, "").map_err(|e| {
        repo_corrupt_switch_error(format!("failed to inspect target tree state: {e}"))
    })?;
    Ok(index)
}

/// Working-tree precondition before switching to `target_commit`. Without
/// `--force` the worktree must be clean relative to the target; with `--force`
/// local tracked changes may be discarded, but untracked overwrites and unsafe
/// gitlink directory transitions are still refused.
pub(crate) async fn ensure_switch_clean_or_force(
    force: bool,
    target_commit: ObjectHash,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    if force {
        ensure_no_untracked_overwrite(target_commit)?;
    } else {
        ensure_clean_status_for_commit(target_commit, output).await?;
    }
    // Creation/reset callers must reject unsafe restores before changing refs.
    restore::preflight_worktree_restore_to_commit(&target_commit)
        .await
        .map_err(CliError::from)?;
    Ok(())
}

pub(crate) fn ensure_no_untracked_overwrite(target_commit: ObjectHash) -> Result<(), SwitchError> {
    let current_index =
        Index::load(path::index()).map_err(|err| SwitchError::StatusCheck(err.to_string()))?;
    let untracked_paths =
        worktree::untracked_workdir_paths(&current_index).map_err(SwitchError::StatusCheck)?;
    let target_index = target_index_for_commit(&target_commit)?;

    if let Some(conflict) = worktree::untracked_overwrite_path(&untracked_paths, &target_index) {
        return Err(SwitchError::UntrackedOverwrite(
            conflict.display().to_string(),
        ));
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
    let result = run_switch(args, output).await.map_err(CliError::from)?;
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

async fn run_switch(args: SwitchArgs, output: &OutputConfig) -> Result<SwitchOutput, SwitchError> {
    let SwitchArgs {
        no_progress: _,
        branch,
        create,
        force_create,
        orphan,
        detach,
        track,
        force,
        ignore_other_worktrees,
        guess,
        no_guess,
    } = args;
    let (previous_branch, previous_commit) = current_switch_state().await?;

    if track {
        let target = branch.ok_or(SwitchError::MissingTrackTarget)?;
        let tracked_target = resolve_tracked_remote_target(&target).await?;
        ensure_switch_clean_or_force(force, tracked_target.commit, output).await?;

        let tracked = switch_to_tracked_remote_branch(tracked_target, output).await?;
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(tracked.local_branch),
            commit: tracked.commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking: Some(SwitchTrackingInfo {
                remote: tracked.remote,
                remote_branch: tracked.remote_branch,
            }),
        });
    }

    if let Some(new_branch_name) = create {
        validate_new_branch_request(&new_branch_name, branch.as_deref(), false).await?;
        match resolve_create_switch_target(branch.as_deref()).await? {
            Some(target_commit) => {
                ensure_switch_clean_or_force(force, target_commit, output).await?
            }
            None => ensure_clean_status(output).await?,
        }

        branch::create_branch_safe(new_branch_name.clone(), branch).await?;
        let created_branch = resolve_created_branch(&new_branch_name).await?;
        // A freshly created branch cannot be checked out in another worktree.
        let commit = switch_to_resolved_branch(created_branch, output, false).await?;
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(new_branch_name),
            commit: commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking: None,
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
        match resolve_create_switch_target(branch.as_deref()).await? {
            Some(target_commit) => {
                ensure_switch_clean_or_force(force, target_commit, output).await?
            }
            None => ensure_clean_status(output).await?,
        }
        if existing.is_some() {
            Branch::delete_branch_result(&new_branch_name, None)
                .await
                .map_err(|e| SwitchError::BranchDelete {
                    branch: new_branch_name.clone(),
                    detail: e.to_string(),
                })?;
        }
        branch::create_branch_safe(new_branch_name.clone(), branch).await?;
        let created_branch = resolve_created_branch(&new_branch_name).await?;
        // A freshly (re)created branch cannot be checked out in another worktree.
        let commit = switch_to_resolved_branch(created_branch, output, false).await?;
        return Ok(SwitchOutput {
            previous_branch,
            previous_commit,
            branch: Some(new_branch_name),
            commit: commit.to_string(),
            created: true,
            detached: false,
            unborn: false,
            already_on: false,
            tracking: None,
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
            detach_head_in_place(commit_hash, NavigationCommand::Switch).await?;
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
        ensure_switch_clean_or_force(force, commit_base, output).await?;

        let commit = switch_to_commit(commit_base, output).await?;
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
            ensure_switch_clean_or_force(force, commit, output).await?;
            let commit = switch_to_commit(commit, output).await?;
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
        None => resolve_switch_branch_target(&branch, guess, no_guess).await?,
    };
    match target {
        SwitchTarget::Local(target_branch) => {
            if previous_branch.as_deref() == Some(target_branch.name.as_str()) {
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

            ensure_switch_clean_or_force(force, target_branch.commit, output).await?;

            let branch = target_branch.name.clone();
            let commit =
                switch_to_resolved_branch(target_branch, output, ignore_other_worktrees).await?;
            Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: Some(branch),
                commit: commit.to_string(),
                created: false,
                detached: false,
                unborn: false,
                already_on: false,
                tracking: None,
            })
        }
        SwitchTarget::GuessTracked(tracked_target) => {
            ensure_switch_clean_or_force(force, tracked_target.commit, output).await?;
            let tracked = switch_to_tracked_remote_branch(tracked_target, output).await?;
            Ok(SwitchOutput {
                previous_branch,
                previous_commit,
                branch: Some(tracked.local_branch),
                commit: tracked.commit.to_string(),
                created: true,
                detached: false,
                unborn: false,
                already_on: false,
                tracking: Some(SwitchTrackingInfo {
                    remote: tracked.remote,
                    remote_branch: tracked.remote_branch,
                }),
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
    remote: String,
    remote_branch: String,
    local_branch: String,
    commit: ObjectHash,
}

async fn switch_to_tracked_remote_branch(
    target: ResolvedTrackedRemoteTarget,
    output: &OutputConfig,
) -> Result<TrackedSwitchResult, SwitchError> {
    let local_branch = target.remote_branch.clone();

    Branch::update_branch(&local_branch, &target.commit.to_string(), None)
        .await
        .map_err(|e| SwitchError::BranchCreate {
            branch: local_branch.clone(),
            detail: e.to_string(),
        })?;
    let mut upstream_output = output.clone();
    if output.is_json() {
        upstream_output.quiet = true;
    }
    branch::set_upstream_safe_with_output(
        &local_branch,
        &format!("{}/{local_branch}", target.remote),
        &upstream_output,
    )
    .await?;
    let commit = switch_to_resolved_branch(
        ResolvedSwitchBranch {
            name: local_branch.clone(),
            commit: target.commit,
        },
        output,
        // A freshly created tracking branch cannot be checked out elsewhere.
        false,
    )
    .await?;
    Ok(TrackedSwitchResult {
        remote: target.remote,
        remote_branch: target.remote_branch,
        local_branch,
        commit,
    })
}

const MAX_ORPHAN_RECOVERY_BYTES: u64 = 512 * 1024 * 1024;
const ORPHAN_RECOVERY_DIR_NAME: &str = "switch-orphan-recovery";

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
enum OrphanCapturedEntryKind {
    Missing,
    File {
        blob_file: String,
        mode: Option<u32>,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct OrphanCapturedEntry {
    path: String,
    kind: OrphanCapturedEntryKind,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct OrphanRecoveryManifest {
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    index_existed: bool,
    entries: Vec<OrphanCapturedEntry>,
}

struct OrphanRecoveryRecord {
    dir: std::path::PathBuf,
    entries: Vec<OrphanCapturedEntry>,
}

fn validate_orphan_tracked_path(rel_path: &str) -> Result<(), SwitchError> {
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
    for comp in components {
        if !matches!(comp, Component::Normal(_)) {
            return Err(SwitchError::DelegatedCli(
                CliError::fatal(format!(
                    "refusing to clear unsafe tracked path '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            ));
        }
    }
    Ok(())
}

fn check_no_symlink_ancestor(workdir: &std::path::Path, rel_path: &str) -> Result<(), SwitchError> {
    use std::{
        fs, io,
        path::{Component, Path, PathBuf},
    };

    let comps: Vec<_> = Path::new(rel_path)
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg),
            _ => None,
        })
        .collect();
    if comps.len() <= 1 {
        return Ok(());
    }
    let mut cur = workdir.to_path_buf();
    let mut rel = PathBuf::new();
    for seg in &comps[..comps.len() - 1] {
        cur.push(seg);
        rel.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SwitchError::DelegatedCli(
                        CliError::fatal(format!(
                            "refusing to traverse symbolic link ancestor '{}' while clearing '{}'",
                            rel.display(),
                            rel_path
                        ))
                        .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                    ));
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
    use std::{fs, io};

    let mut targets = Vec::new();
    for entry in index.tracked_entries(0) {
        validate_orphan_tracked_path(&entry.name)?;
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

        targets.push(entry.name.clone());
    }
    targets.sort();
    targets.dedup();
    Ok(targets)
}

fn sync_file_if_enabled(path: &std::path::Path) -> std::io::Result<()> {
    if crate::utils::atomic_write::sync_data_enabled() {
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

fn write_orphan_recovery_record(
    storage_dir: &std::path::Path,
    workdir: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    previous_branch: Option<&str>,
    previous_commit: Option<&str>,
) -> Result<OrphanRecoveryRecord, SwitchError> {
    use std::{fs, io};

    let base_dir = storage_dir.join(ORPHAN_RECOVERY_DIR_NAME);
    let run_id = format!(
        "run-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let run_dir = base_dir.join(run_id);
    let files_dir = run_dir.join("files");

    let fail_cleanup = |dir: &std::path::Path, msg: String| -> SwitchError {
        let _ = fs::remove_dir_all(dir);
        SwitchError::DelegatedCli(
            CliError::fatal(msg).with_stable_code(StableErrorCode::IoWriteFailed),
        )
    };

    fs::create_dir_all(&files_dir).map_err(|err| {
        SwitchError::DelegatedCli(
            CliError::fatal(format!(
                "failed to create orphan recovery directory '{}': {err}",
                files_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed),
        )
    })?;

    if let Some(bytes) = orig_index_bytes {
        let orig_idx_path = run_dir.join("index.orig");
        if let Err(err) =
            fs::write(&orig_idx_path, bytes).and_then(|()| sync_file_if_enabled(&orig_idx_path))
        {
            return Err(fail_cleanup(
                &run_dir,
                format!("failed to persist original index snapshot: {err}"),
            ));
        }
    }

    let mut total_bytes: u64 = 0;
    let mut entries = Vec::with_capacity(delete_targets.len());

    for (idx, rel_path) in delete_targets.iter().enumerate() {
        let abs = workdir.join(rel_path);
        match fs::symlink_metadata(&abs) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                entries.push(OrphanCapturedEntry {
                    path: rel_path.clone(),
                    kind: OrphanCapturedEntryKind::Missing,
                });
            }
            Err(err) => {
                return Err(fail_cleanup(
                    &run_dir,
                    format!("failed to inspect '{rel_path}' for recovery snapshot: {err}"),
                ));
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = match fs::read_link(&abs) {
                    Ok(t) => t.to_string_lossy().into_owned(),
                    Err(err) => {
                        return Err(fail_cleanup(
                            &run_dir,
                            format!("failed to read symlink '{rel_path}' for recovery: {err}"),
                        ));
                    }
                };
                total_bytes = total_bytes.saturating_add(target.len() as u64);
                if total_bytes > MAX_ORPHAN_RECOVERY_BYTES {
                    return Err(fail_cleanup(
                        &run_dir,
                        format!(
                            "orphan recovery snapshot exceeded the {MAX_ORPHAN_RECOVERY_BYTES}-byte limit"
                        ),
                    ));
                }
                entries.push(OrphanCapturedEntry {
                    path: rel_path.clone(),
                    kind: OrphanCapturedEntryKind::Symlink { target },
                });
            }
            Ok(meta) => {
                let bytes = match fs::read(&abs) {
                    Ok(b) => b,
                    Err(err) => {
                        return Err(fail_cleanup(
                            &run_dir,
                            format!("failed to read '{rel_path}' for recovery snapshot: {err}"),
                        ));
                    }
                };
                total_bytes = total_bytes.saturating_add(bytes.len() as u64);
                if total_bytes > MAX_ORPHAN_RECOVERY_BYTES {
                    return Err(fail_cleanup(
                        &run_dir,
                        format!(
                            "orphan recovery snapshot exceeded the {MAX_ORPHAN_RECOVERY_BYTES}-byte limit"
                        ),
                    ));
                }
                let blob_file = format!("{idx}.bin");
                let dest = files_dir.join(&blob_file);
                if let Err(err) =
                    fs::write(&dest, &bytes).and_then(|()| sync_file_if_enabled(&dest))
                {
                    return Err(fail_cleanup(
                        &run_dir,
                        format!("failed to write recovery bytes for '{rel_path}': {err}"),
                    ));
                }
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    Some(meta.permissions().mode())
                };
                #[cfg(not(unix))]
                let mode = {
                    let _ = meta;
                    None
                };
                entries.push(OrphanCapturedEntry {
                    path: rel_path.clone(),
                    kind: OrphanCapturedEntryKind::File { blob_file, mode },
                });
            }
        }
    }

    let manifest = OrphanRecoveryManifest {
        previous_branch: previous_branch.map(str::to_string),
        previous_commit: previous_commit.map(str::to_string),
        index_existed: orig_index_bytes.is_some(),
        entries: entries.clone(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|err| {
        fail_cleanup(
            &run_dir,
            format!("failed to serialize orphan recovery manifest: {err}"),
        )
    })?;
    let manifest_path = run_dir.join("manifest.json");
    if let Err(err) = fs::write(&manifest_path, &manifest_bytes)
        .and_then(|()| sync_file_if_enabled(&manifest_path))
    {
        return Err(fail_cleanup(
            &run_dir,
            format!("failed to write orphan recovery manifest: {err}"),
        ));
    }
    let _ = sync_parent_dir_if_enabled(&manifest_path);

    Ok(OrphanRecoveryRecord {
        dir: run_dir,
        entries,
    })
}

fn restore_worktree_from_recovery_record(
    workdir: &std::path::Path,
    record: &OrphanRecoveryRecord,
    indices_to_restore: &[usize],
) -> Result<(), String> {
    use std::fs;

    let files_dir = record.dir.join("files");
    for &idx in indices_to_restore {
        let Some(entry) = record.entries.get(idx) else {
            continue;
        };
        let abs = workdir.join(&entry.path);
        match &entry.kind {
            OrphanCapturedEntryKind::Missing => {}
            OrphanCapturedEntryKind::File { blob_file, mode } => {
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        format!("failed to recreate parent dir for '{}': {err}", entry.path)
                    })?;
                }
                let bytes = fs::read(files_dir.join(blob_file)).map_err(|err| {
                    format!("failed to read recovery blob for '{}': {err}", entry.path)
                })?;
                fs::write(&abs, &bytes)
                    .map_err(|err| format!("failed to restore '{}': {err}", entry.path))?;
                #[cfg(unix)]
                if let Some(bits) = mode {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&abs, fs::Permissions::from_mode(*bits));
                }
                #[cfg(not(unix))]
                let _ = mode;
            }
            OrphanCapturedEntryKind::Symlink { target } => {
                if let Some(parent) = abs.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        format!("failed to recreate parent dir for '{}': {err}", entry.path)
                    })?;
                }
                #[cfg(unix)]
                {
                    let _ = fs::remove_file(&abs);
                    std::os::unix::fs::symlink(target, &abs).map_err(|err| {
                        format!("failed to restore symlink '{}': {err}", entry.path)
                    })?;
                }
                #[cfg(not(unix))]
                {
                    let _ = target;
                }
            }
        }
    }
    Ok(())
}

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
        staged: std::path::PathBuf,
    },
    CopiedFile {
        staged: std::path::PathBuf,
        modified: Option<std::time::SystemTime>,
    },
    Symlink {
        target: std::path::PathBuf,
        #[cfg(windows)]
        is_dir: bool,
    },
}

/// Lossless same-filesystem staging dir for non-force `switch --orphan`
/// rollback. Moving clean files here with `fs::rename` is O(1) zero-copy,
/// imposes no size cap, and preserves materialized LFS payloads, CRLF bytes,
/// symlinks, modes, and mtimes byte-for-byte. On cross-device (`EXDEV`)
/// layouts, regular files preserve their modification time via
/// `File::set_modified` and symlinks record their raw link target without
/// ever following the link.
struct CleanOrphanRollbackStaging {
    dir: std::path::PathBuf,
    moved: Vec<(String, CleanStagedKind)>,
}

impl CleanOrphanRollbackStaging {
    fn create(storage_dir: &std::path::Path) -> Result<Self, SwitchError> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = storage_dir
            .join("switch-orphan-staging")
            .join(format!("{}-{nanos}", std::process::id()));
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

    fn stage_remove(
        &mut self,
        idx: usize,
        rel_path: &str,
        abs: &std::path::Path,
    ) -> std::io::Result<bool> {
        use std::{fs, io};

        let staged = self.dir.join(format!("{idx:08}.entry"));
        match fs::rename(abs, &staged) {
            Ok(()) => {
                self.moved
                    .push((rel_path.to_string(), CleanStagedKind::Renamed { staged }));
                Ok(true)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) if is_cross_device_link(&err) => {
                // Cross-device fallback (e.g. separate `.libra` mount): inspect
                // without following symlinks and preserve link target / mtime.
                let meta = fs::symlink_metadata(abs)?;
                if meta.file_type().is_symlink() {
                    let target = fs::read_link(abs)?;
                    #[cfg(windows)]
                    let is_dir = {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                        (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
                    };
                    fs::remove_file(abs)?;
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
                    fs::remove_file(abs)?;
                    self.moved.push((
                        rel_path.to_string(),
                        CleanStagedKind::CopiedFile { staged, modified },
                    ));
                }
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    fn restore_all(&self, workdir: &std::path::Path) -> Result<(), String> {
        use std::fs;

        for (rel_path, kind) in self.moved.iter().rev() {
            let abs = workdir.join(rel_path);
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    format!("failed to recreate parent dir for '{rel_path}': {err}")
                })?;
            }
            match kind {
                CleanStagedKind::Renamed { staged } => {
                    fs::rename(staged, &abs)
                        .map_err(|err| format!("failed to restore '{rel_path}': {err}"))?;
                }
                CleanStagedKind::CopiedFile { staged, modified } => {
                    fs::copy(staged, &abs)
                        .map_err(|err| format!("failed to restore '{rel_path}': {err}"))?;
                    if let Some(mtime) = modified {
                        let file =
                            fs::OpenOptions::new()
                                .write(true)
                                .open(&abs)
                                .map_err(|err| {
                                    format!("failed to open restored '{rel_path}' for mtime: {err}")
                                })?;
                        file.set_modified(*mtime).map_err(|err| {
                            format!("failed to restore mtime for '{rel_path}': {err}")
                        })?;
                    }
                    let _ = fs::remove_file(staged);
                }
                CleanStagedKind::Symlink {
                    target,
                    #[cfg(windows)]
                    is_dir,
                } => {
                    let _ = fs::remove_file(&abs);
                    #[cfg(unix)]
                    {
                        std::os::unix::fs::symlink(target, &abs).map_err(|err| {
                            format!("failed to restore symlink '{rel_path}': {err}")
                        })?;
                    }
                    #[cfg(windows)]
                    {
                        let res = if *is_dir {
                            std::os::windows::fs::symlink_dir(target, &abs)
                        } else {
                            std::os::windows::fs::symlink_file(target, &abs)
                        };
                        res.map_err(|err| {
                            format!("failed to restore symlink '{rel_path}': {err}")
                        })?;
                    }
                    #[cfg(not(any(unix, windows)))]
                    {
                        let _ = target;
                        return Err(format!(
                            "symlink rollback is unsupported on this platform for '{rel_path}'"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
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

async fn execute_orphan_clear_and_head_publish<F, Fut>(
    workdir: &std::path::Path,
    index_path: &std::path::Path,
    delete_targets: &[String],
    orig_index_bytes: Option<&[u8]>,
    mut clean_staging: Option<CleanOrphanRollbackStaging>,
    recovery_record: Option<OrphanRecoveryRecord>,
    publish_head: F,
) -> Result<(), SwitchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), SwitchError>>,
{
    use std::{fs, io};

    let mut deleted_indices: Vec<usize> = Vec::new();
    for (idx, rel_path) in delete_targets.iter().enumerate() {
        let abs = workdir.join(rel_path);
        let remove_res: io::Result<bool> = if let Some(ref mut staging) = clean_staging {
            staging.stage_remove(idx, rel_path, &abs)
        } else {
            match fs::remove_file(&abs) {
                Ok(()) => Ok(true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(err) => Err(err),
            }
        };
        match remove_res {
            Ok(true) => {
                deleted_indices.push(idx);
                prune_empty_parent_dirs(workdir, &abs);
            }
            Ok(false) => {
                // Already deleted on disk; treat as deleted per ADR-I1045-01.
            }
            Err(err) => {
                let delete_msg = format!("failed to remove tracked file '{rel_path}': {err}");
                if let Some(ref record) = recovery_record {
                    match restore_worktree_from_recovery_record(workdir, record, &deleted_indices) {
                        Ok(()) => {
                            let _ = fs::remove_dir_all(&record.dir);
                            return Err(SwitchError::DelegatedCli(
                                CliError::fatal(delete_msg)
                                    .with_stable_code(StableErrorCode::IoWriteFailed),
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
                } else if let Some(ref staging) = clean_staging {
                    match staging.restore_all(workdir) {
                        Ok(()) => {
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
                    CliError::fatal(delete_msg).with_stable_code(StableErrorCode::IoWriteFailed),
                ));
            }
        }
    }

    if let Err(err) = publish_empty_index_atomically(index_path) {
        let idx_msg = format!("failed to publish empty index for orphan switch: {err}");
        if let Some(ref record) = recovery_record {
            match restore_worktree_from_recovery_record(workdir, record, &deleted_indices) {
                Ok(()) => {
                    let _ = fs::remove_dir_all(&record.dir);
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
        } else if let Some(ref staging) = clean_staging {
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
        if let Some(ref record) = recovery_record {
            if let Err(wt_restore_err) =
                restore_worktree_from_recovery_record(workdir, record, &deleted_indices)
            {
                rollback_errors.push(format!(
                    "worktree restore failed ({wt_restore_err}); recovery data kept at '{}'",
                    record.dir.display()
                ));
            } else if rollback_errors.is_empty() {
                let _ = fs::remove_dir_all(&record.dir);
            }
        } else if let Some(ref staging) = clean_staging {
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
        let _ = fs::remove_dir_all(&record.dir);
    }
    if let Some(staging) = clean_staging {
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
                Some(CleanOrphanRollbackStaging::create(&storage_dir)?),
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

async fn switch_head_to_unborn_branch(
    branch_name: &str,
    navigation_command: NavigationCommand,
) -> Result<(), SwitchError> {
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

/// change the working directory to the version of commit_hash
async fn switch_to_commit(
    commit_hash: ObjectHash,
    output: &OutputConfig,
) -> Result<ObjectHash, SwitchError> {
    move_to_commit(commit_hash, NavigationCommand::Switch, output).await
}

pub(crate) async fn checkout_to_commit(
    commit_hash: ObjectHash,
    output: &OutputConfig,
) -> Result<ObjectHash, SwitchError> {
    move_to_commit(commit_hash, NavigationCommand::Checkout, output).await
}

async fn move_to_commit(
    commit_hash: ObjectHash,
    navigation_command: NavigationCommand,
    output: &OutputConfig,
) -> Result<ObjectHash, SwitchError> {
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;

    // Case-collision preflight BEFORE any mutation — refusing after the
    // HEAD update would strand HEAD on the target with an unrestored tree.
    guard_target_tree_case(&commit_hash)
        .await
        .map_err(SwitchError::CaseCollision)?;
    // Restore runs after publishing HEAD, so reject directory transitions now.
    restore::preflight_worktree_restore_to_commit(&commit_hash)
        .await
        .map_err(CliError::from)?;

    let action = navigation_reflog_action(
        navigation_command,
        from_ref_name,
        short_object_id(commit_hash),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: commit_hash.to_string(),
        action,
    };

    update_head_with_reflog_auto(Head::Detached(commit_hash), context).await?;

    // Only restore the working directory *after* HEAD has been successfully updated.
    restore_to_commit(commit_hash, output).await?;
    Ok(commit_hash)
}

/// Detach HEAD at `commit_hash` without restoring the worktree. Used for
/// bare `--detach` (same commit as the current HEAD) so uncommitted edits
/// are kept.
pub(crate) async fn detach_head_in_place(
    commit_hash: ObjectHash,
    navigation_command: NavigationCommand,
) -> Result<ObjectHash, SwitchError> {
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;
    let action = navigation_reflog_action(
        navigation_command,
        from_ref_name,
        short_object_id(commit_hash),
    );
    let context = ReflogContext {
        old_oid,
        new_oid: commit_hash.to_string(),
        action,
    };

    update_head_with_reflog_auto(Head::Detached(commit_hash), context).await?;
    Ok(commit_hash)
}

async fn switch_to_resolved_branch(
    target_branch: ResolvedSwitchBranch,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
) -> Result<ObjectHash, SwitchError> {
    move_to_resolved_branch(
        target_branch,
        NavigationCommand::Switch,
        output,
        ignore_other_worktrees,
    )
    .await
}

pub(crate) async fn checkout_to_branch(
    branch_name: String,
    target_commit_id: ObjectHash,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
) -> Result<ObjectHash, SwitchError> {
    move_to_resolved_branch(
        ResolvedSwitchBranch {
            name: branch_name,
            commit: target_commit_id,
        },
        NavigationCommand::Checkout,
        output,
        ignore_other_worktrees,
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

async fn move_to_resolved_branch(
    target_branch: ResolvedSwitchBranch,
    navigation_command: NavigationCommand,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
) -> Result<ObjectHash, SwitchError> {
    let ResolvedSwitchBranch {
        name: branch_name,
        commit: target_commit_id,
    } = target_branch;
    let (old_oid, from_ref_name) = current_navigation_state_auto().await?;

    if from_ref_name == branch_name {
        // No-op: already on the target branch. The "Already on" message is
        // rendered by render_switch_output() based on the `already_on` flag,
        // so we must not emit anything here (it would corrupt --json stdout).
        return Ok(target_commit_id);
    }

    // Part C W0 (§C.11): branches are SHARED across worktrees, so refuse
    // switching to a branch already checked out in another worktree (both would
    // move the same pointer). Unlike Git, `--ignore-other-worktrees` does NOT
    // bypass this in a multi-worktree repo (intentionally-different): Libra
    // never allows the same branch checked out twice. Detach instead to share
    // the tip read-only. Single-worktree repos never hit this (no collision).
    // W3-s2 (§C.7): the check and the HEAD publication below hold the
    // repository-wide branch-attach lock, closing the race with a
    // concurrent `worktree add <path> <branch>` (which holds it across ITS
    // final check + seed).
    let _attach_lock = crate::utils::util::acquire_branch_attach_lock().map_err(|error| {
        SwitchError::HeadUpdate(format!("cannot acquire the branch-attach lock: {error}"))
    })?;
    // Fail-closed probe (W3-s2): a query failure refuses the switch — it
    // must never read as "the branch is free". Covers every scope; the
    // current scope cannot appear here (the already-on case returned
    // earlier).
    let other_scope = Head::branch_checked_out_anywhere_result(&branch_name)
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

    let action = navigation_reflog_action(navigation_command, from_ref_name, branch_name.clone());
    // Case-collision preflight BEFORE any mutation (see the detached flow).
    guard_target_tree_case(&target_commit_id)
        .await
        .map_err(SwitchError::CaseCollision)?;
    restore::preflight_worktree_restore_to_commit(&target_commit_id)
        .await
        .map_err(CliError::from)?;
    let context = ReflogContext {
        old_oid,
        new_oid: target_commit_id.to_string(),
        action,
    };

    // `log_for_branch` is `false`. This is the key insight for `switch`/`checkout`.
    update_head_with_reflog_auto(Head::Branch(branch_name.clone()), context).await?;
    drop(_attach_lock);

    restore_to_commit(target_commit_id, output).await?;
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
    crate::utils::path_case::guard_tree_case_collisions(&paths).await
}

pub(crate) async fn restore_to_commit(
    commit_id: ObjectHash,
    output: &OutputConfig,
) -> Result<(), SwitchError> {
    let restore_args = RestoreArgs {
        overlay: false,
        no_overlay: false,
        ours: false,
        theirs: false,
        ignore_unmerged: false,
        merge: false,
        conflict: None,
        worktree: true,
        staged: true,
        source: Some(commit_id.to_string()),
        pathspec: vec![util::working_dir_string()],
        pathspec_from_file: None,
        pathspec_file_nul: false,
        no_progress: false,
    };
    restore::execute_safe(restore_args, &output.child_output_config()).await?;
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
}
