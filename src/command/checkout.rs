//! Handles checkout-style flows to show the current branch, switch to existing branches, or create and switch to a new one using restore utilities.

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use serde::Serialize;

use crate::{
    command::{
        branch, load_object, pull,
        restore::{self, RestoreArgs},
        switch,
    },
    info_println,
    internal::{
        branch::{Branch, BranchStoreError, is_ai_managed_branch},
        head::Head,
        repo_hooks::{RepoHook, run_advisory_repo_hook},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util::{
            CommitBaseError, ambiguous_short_oid_error, get_commit_base, get_commit_base_typed,
        },
    },
};

const CHECKOUT_EXAMPLES: &str = "\
NOTE:
    libra checkout is a branch compatibility surface. New code paths
    should prefer:
      - `libra switch <branch>` / `libra switch -c <branch>` for branch
        navigation and creation
      - `libra restore <path>` to restore files from the index or HEAD

EXAMPLES:
    libra checkout                         Show the current branch
    libra checkout main                    Switch to a branch (prefer: libra switch main)
    libra checkout -                       Return to the previous checkout target
    libra checkout feature-x               Switch to another branch (prefer: libra switch feature-x)
    libra checkout -b feature-x            Create + switch to a new branch (prefer: libra switch -c feature-x)
    libra checkout --orphan fresh-start    Create an unborn orphan branch (prefer: libra switch --orphan fresh-start)
    libra checkout --detach                Detach HEAD at the current commit
    libra checkout --detach main           Detach HEAD at a branch's commit instead of switching
    libra checkout -t origin/main          --track accepted; remote checkout tracks via DWIM
    libra checkout -- file.txt             Restore a path from the index (prefer: libra restore file.txt)
    libra checkout HEAD -- file.txt        Restore a path from HEAD into index + worktree
    libra --json checkout main             Structured compatibility output
    libra checkout --quiet main            Switch without informational stdout";

#[derive(Parser, Debug)]
#[command(after_help = CHECKOUT_EXAMPLES)]
pub struct CheckoutArgs {
    /// Target branch, commit, or tag; use `-` for the previous checkout target
    branch: Option<String>,

    /// Create and switch to a new branch with the same content as the current branch
    #[clap(short = 'b', group = "sub")]
    new_branch: Option<String>,

    /// Create or reset a branch and switch to it
    #[clap(short = 'B', group = "sub")]
    force_new_branch: Option<String>,

    /// Create an unborn orphan branch and switch to it, preserving the index/worktree
    #[clap(long = "orphan", group = "sub")]
    orphan_branch: Option<String>,

    /// Proceed even when the working tree/index differs from HEAD, discarding
    /// local modifications to tracked files. Untracked files are still preserved.
    #[clap(short = 'f', long = "force")]
    force: bool,

    /// Detach HEAD at the named commit even when it is a branch (rather than
    /// switching to the branch).
    #[clap(short = 'd', long = "detach")]
    detach: bool,

    /// Set up upstream tracking when checking out a remote-tracking branch.
    /// Libra always configures tracking for a remote-tracking checkout (DWIM),
    /// so `--track` is accepted for Git parity and requests behavior Libra
    /// already performs; it has no effect for a non-remote target. For
    /// explicit, standalone tracking setup use `libra switch --track`.
    #[clap(short = 't', long = "track")]
    track: bool,

    /// Check out a branch even if it is already checked out in another worktree.
    /// Accepted for Git parity, but NOT honored against a real collision: each
    /// worktree owns its HEAD, and one branch may be checked out by at most one
    /// live worktree (ADR-0714-09), so checking out a branch held by another
    /// worktree is refused with or without this flag. It is a silent no-op in a
    /// single-worktree repository.
    #[clap(long = "ignore-other-worktrees")]
    ignore_other_worktrees: bool,

    /// Do not show a progress meter. Accepted for Git parity and is a no-op:
    /// Libra's checkout never renders a progress meter, so there is nothing to
    /// suppress.
    #[clap(long = "no-progress")]
    no_progress: bool,

    /// Check out paths in overlay mode (the default): only create or update
    /// paths present in the source; tracked paths absent from the source are
    /// left alone rather than removed. Toggle pair with `--no-overlay`; the
    /// last one wins.
    #[clap(long = "overlay", overrides_with = "no_overlay")]
    overlay: bool,

    /// Do not check out paths in overlay mode: tracked paths missing from the
    /// source are removed from the working tree and index. Toggle pair with
    /// `--overlay`; the last one wins.
    #[clap(long = "no-overlay", overrides_with = "overlay")]
    no_overlay: bool,

    /// Check out stage #2 (ours) for unmerged paths
    #[clap(short = '2', long = "ours", conflicts_with = "theirs")]
    ours: bool,

    /// Check out stage #3 (theirs) for unmerged paths
    #[clap(short = '3', long = "theirs", conflicts_with = "ours")]
    theirs: bool,

    /// Interactively select hunks to check out from the index or a tree-ish
    #[clap(short = 'p', long = "patch")]
    patch: bool,

    /// Auto-advance after each hunk decision in patch mode (the default). Last
    /// one wins against `--no-auto-advance`.
    #[clap(
        long = "auto-advance",
        overrides_with_all = ["auto_advance", "no_auto_advance"]
    )]
    auto_advance: bool,

    /// Stay on the current hunk after `y`/`n` in patch mode and enable `>`/`<`
    /// file navigation. Requires `-p`/`--patch`.
    #[clap(
        long = "no-auto-advance",
        overrides_with_all = ["auto_advance", "no_auto_advance"]
    )]
    no_auto_advance: bool,

    /// Generate patch-mode hunks with `<n>` lines of context (default 3).
    /// Requires `-p`/`--patch`.
    #[clap(short = 'U', long = "unified", value_name = "N")]
    unified: Option<usize>,

    /// Show context between patch-mode hunks up to `<n>` lines, merging close
    /// hunks. Requires `-p`/`--patch`.
    #[clap(long = "inter-hunk-context", value_name = "N")]
    inter_hunk_context: Option<usize>,

    /// Paths written WITHOUT the `--` separator (`checkout <rev> <path>`),
    /// which Git also accepts. These follow the revision-first grammar, so a
    /// lone token that names a revision keeps its branch meaning; see
    /// `disambiguate_path_argument`.
    #[clap(value_name = "pathspec")]
    trailing_paths: Vec<String>,

    /// Paths after an explicit `--` separator. These ALWAYS mean paths, even
    /// when the token also names a branch (Git's separator contract).
    #[clap(last = true, value_name = "pathspec")]
    pathspec: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CheckoutOutput {
    action: String,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
    short_commit: Option<String>,
    switched: bool,
    created: bool,
    pulled: bool,
    already_on: bool,
    detached: bool,
    tracking: Option<CheckoutTrackingOutput>,
    restore: Option<restore::RestoreOutput>,
}

#[derive(Debug, Clone, Serialize)]
struct CheckoutTrackingOutput {
    remote: String,
    remote_branch: String,
}

#[derive(Debug, thiserror::Error)]
enum CheckoutError {
    #[error("checking out '{0}' branch is not allowed")]
    CheckingOutBranchBlocked(String),

    #[error("creating/switching to '{0}' branch is not allowed")]
    CreatingBranchBlocked(String),

    #[error("switching to '{0}' branch is not allowed")]
    SwitchingToBranchBlocked(String),

    #[error("branch '{0}' not found")]
    BranchNotFound(String),

    #[error("path specification '{0}' did not match any files known to libra")]
    PathSpecNotMatched(String),

    #[error("unstaged changes, can't switch branch")]
    DirtyUnstaged,

    #[error("uncommitted changes, can't switch branch")]
    DirtyUncommitted,

    #[error("untracked working tree file would be overwritten by checkout: {0}")]
    UntrackedOverwrite(String),

    #[error("checkout path mode cannot be combined with {0}")]
    InvalidPathMode(String),

    #[error("failed to {context}: {detail}")]
    BranchStoreRead { context: String, detail: String },

    #[error("failed to {context}: {detail}")]
    BranchStoreCorrupt { context: String, detail: String },

    #[error("'{0}' is not a valid object name for checkout")]
    InvalidObjectName(String),

    #[error("You are on a branch yet to be born")]
    UnbornHead,

    #[error("failed to create branch '{branch}': {detail}")]
    BranchCreate { branch: String, detail: String },

    #[error("checkout remote branch left HEAD without a commit")]
    RemoteHeadMissing,

    #[error("failed to {stage} during remote branch checkout: {}", source.message())]
    RemoteSyncFailed {
        stage: &'static str,
        #[source]
        source: Box<CliError>,
    },

    #[error(transparent)]
    DelegatedCli(#[from] CliError),
}

impl From<CheckoutError> for CliError {
    fn from(error: CheckoutError) -> Self {
        match error {
            CheckoutError::CheckingOutBranchBlocked(branch) => {
                CliError::fatal(format!("checking out '{}' branch is not allowed", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::CreatingBranchBlocked(branch) => CliError::fatal(format!(
                "creating/switching to '{}' branch is not allowed",
                branch
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget),

            CheckoutError::SwitchingToBranchBlocked(branch) => {
                CliError::fatal(format!("switching to '{}' branch is not allowed", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::BranchNotFound(branch) => {
                CliError::fatal(format!("branch '{}' not found", branch))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }

            CheckoutError::PathSpecNotMatched(spec) => CliError::fatal(format!(
                "path specification '{}' did not match any files known to libra",
                spec
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget),

            CheckoutError::DirtyUnstaged | CheckoutError::DirtyUncommitted => {
                CliError::failure("local changes would be overwritten by checkout")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }

            CheckoutError::UntrackedOverwrite(path) => CliError::failure(format!(
                "local changes would be overwritten by checkout: {path}"
            ))
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),

            CheckoutError::InvalidPathMode(flag) => CliError::fatal(format!(
                "checkout path mode cannot be combined with {flag}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(
                "use 'libra restore' for file restoration, or omit '--' for branch checkout",
            ),

            CheckoutError::BranchStoreRead { context, detail } => {
                CliError::fatal(format!("failed to {context}: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            CheckoutError::BranchStoreCorrupt { context, detail } => {
                CliError::fatal(format!("failed to {context}: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
            CheckoutError::InvalidObjectName(name) => CliError::fatal(format!(
                "pathspec '{name}' did not match any files known to libra"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("check the branch name, commit hash, or tag and try again."),
            CheckoutError::BranchCreate { branch, detail } => {
                CliError::fatal(format!("failed to create branch '{branch}': {detail}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CheckoutError::RemoteHeadMissing => {
                CliError::fatal("checkout remote branch left HEAD without a commit")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            CheckoutError::RemoteSyncFailed { stage, source } => {
                let inner = *source;
                let stable_code = inner.stable_code();
                let message = format!(
                    "failed to {stage} during remote branch checkout: {}",
                    inner.message()
                );
                let wrapped = match inner.kind() {
                    crate::utils::error::CliErrorKind::Fatal => CliError::fatal(message),
                    _ => CliError::failure(message),
                };
                wrapped.with_stable_code(stable_code)
            }
            CheckoutError::UnbornHead => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            CheckoutError::DelegatedCli(err) => err,
        }
    }
}

pub async fn execute(args: CheckoutArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Validates target branch names and blocks the internal `intent` branch.
/// - May create a branch when `-b` is supplied.
/// - Switches HEAD/current branch and restores the working tree to the target.
/// - Emits status messages through [`OutputConfig`].
///
/// # Errors
/// Returns [`CliError`] when the target branch is invalid or missing, local
/// changes would be overwritten, branch creation fails, or checkout/restore
/// writes fail.
pub async fn execute_safe(args: CheckoutArgs, output: &OutputConfig) -> CliResult<()> {
    let result = run_checkout(args, output).await.map_err(CliError::from)?;
    if !matches!(result.action.as_str(), "show-current" | "already-on") {
        let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
        let old = result
            .previous_commit
            .clone()
            .unwrap_or_else(|| zero.clone());
        let new = result.commit.clone().unwrap_or(zero);
        let branch_checkout = if result.action == "restore-paths" {
            "0"
        } else {
            "1"
        };
        run_advisory_repo_hook(
            RepoHook::PostCheckout,
            &[old, new, branch_checkout.to_string()],
            None,
            output,
        )
        .await;
    }
    render_checkout_output(&result, output)
}

async fn run_checkout(
    mut args: CheckoutArgs,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    if args.patch && args.overlay {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("options '-p' and '--overlay' cannot be used together")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.no_auto_advance && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--no-auto-advance' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.unified.is_some() && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--unified' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }
    if args.inter_hunk_context.is_some() && !args.patch {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal("the option '--inter-hunk-context' requires '--patch'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    // Git accepts `checkout <path>` and `checkout <rev> <path>` without the
    // `--` separator; a lone token that names no revision but does match the
    // index is a pathspec (issue #522 scenario 3: `checkout file0` used to be
    // read as a branch and refused with "local changes would be overwritten").
    disambiguate_path_argument(&mut args).await;
    // The two spellings converge here: `--`-separated paths are unconditional
    // pathspecs, while `checkout <rev> <path>` carries the same meaning.
    if args.pathspec.is_empty() && !args.trailing_paths.is_empty() {
        args.pathspec = std::mem::take(&mut args.trailing_paths);
    }

    if args.patch || !args.pathspec.is_empty() {
        return restore_checkout_paths(args).await;
    }

    if args.overlay || args.no_overlay {
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage("'--[no]-overlay' cannot be used with switching branches")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    if args.ours || args.theirs {
        let flag = if args.ours { "--ours" } else { "--theirs" };
        return Err(CheckoutError::DelegatedCli(
            CliError::command_usage(format!("'{flag}' cannot be used with switching branches"))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ));
    }

    if args.branch.as_deref() == Some("-")
        && args.new_branch.is_none()
        && args.force_new_branch.is_none()
        && args.orphan_branch.is_none()
    {
        match switch::resolve_previous_checkout_target()
            .await
            .map_err(map_switch_error)?
        {
            switch::PreviousCheckoutTarget::Branch { name, .. } => {
                args.branch = Some(name);
            }
            switch::PreviousCheckoutTarget::Detached { commit } => {
                args.branch = Some(commit.to_string());
                args.detach = true;
            }
        }
    }

    if let Some(ref branch_name) = args.branch
        && is_ai_managed_branch(branch_name)
    {
        return Err(CheckoutError::CheckingOutBranchBlocked(branch_name.clone()));
    }
    if let Some(ref new_branch_name) = args.new_branch
        && is_ai_managed_branch(new_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            new_branch_name.clone(),
        ));
    }
    if let Some(ref force_new_branch_name) = args.force_new_branch
        && is_ai_managed_branch(force_new_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            force_new_branch_name.clone(),
        ));
    }
    if let Some(ref orphan_branch_name) = args.orphan_branch
        && is_ai_managed_branch(orphan_branch_name)
    {
        return Err(CheckoutError::CreatingBranchBlocked(
            orphan_branch_name.clone(),
        ));
    }

    let previous_branch = current_branch_result().await?;
    let previous_commit = current_commit_string().await?;

    if args.detach && args.branch.is_none() {
        let Some(commit) = previous_commit.as_deref() else {
            return Err(CheckoutError::UnbornHead);
        };
        let commit_id = crate::internal::object_format::parse_repo_oid(commit).map_err(|_| {
            CheckoutError::BranchStoreCorrupt {
                context: "resolve HEAD for --detach".to_string(),
                detail: format!("invalid HEAD commit '{commit}'"),
            }
        })?;
        switch::detach_head_in_place(commit_id, switch::NavigationCommand::Checkout)
            .await
            .map_err(map_switch_error)?;
        return Ok(CheckoutOutput {
            action: "detach".to_string(),
            previous_branch,
            previous_commit: previous_commit.clone(),
            branch: None,
            commit: Some(commit_id.to_string()),
            short_commit: Some(short_oid(&commit_id.to_string())),
            switched: true,
            created: false,
            pulled: false,
            already_on: false,
            detached: true,
            tracking: None,
            restore: None,
        });
    }

    // Match Git behavior: checking out the current branch is a no-op and should
    // not be blocked by unrelated local changes. `--detach` is the exception:
    // `checkout --detach <current-branch>` still detaches HEAD at its commit.
    if let Some(ref target_branch) = args.branch
        && previous_branch.as_ref() == Some(target_branch)
        && !args.detach
        && args.new_branch.is_none()
        && args.force_new_branch.is_none()
        && args.orphan_branch.is_none()
    {
        return Ok(CheckoutOutput {
            action: "already-on".to_string(),
            previous_branch,
            previous_commit: previous_commit.clone(),
            branch: Some(target_branch.clone()),
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: true,
            detached: false,
            tracking: None,
            restore: None,
        });
    }

    if let Some(orphan_branch) = args.orphan_branch {
        if let Some(start_point) = args.branch {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage("checkout --orphan does not accept a start-point")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(format!(
                        "run 'libra checkout --orphan {orphan_branch}' without '{start_point}'."
                    )),
            ));
        }
        let switch_output = switch::switch_to_orphan_branch(
            orphan_branch.clone(),
            previous_branch,
            previous_commit,
            switch::NavigationCommand::Checkout,
            args.force,
            output,
        )
        .await
        .map_err(map_switch_error)?;
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch: switch_output.previous_branch,
            previous_commit: switch_output.previous_commit,
            branch: Some(orphan_branch),
            commit: None,
            short_commit: None,
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            restore: None,
        });
    }

    if let Some(new_branch) = args.new_branch {
        let start_point = args.branch;
        let target_commit = resolve_checkout_create_startpoint(start_point.as_deref()).await?;
        let clean_status =
            switch::ensure_switch_clean_or_force(args.force, target_commit, output).await;
        map_switch_preflight(clean_status)?;

        let child_output = silent_child_output(output);
        let commit =
            create_and_switch_new_branch(&new_branch, start_point, args.track, &child_output)
                .await?;
        let commit = commit.to_string();
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch,
            previous_commit,
            branch: Some(new_branch),
            short_commit: Some(short_oid(&commit)),
            commit: Some(commit),
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            restore: None,
        });
    }

    if let Some(new_branch) = args.force_new_branch {
        let start_point = args.branch;
        let target_commit = resolve_checkout_create_startpoint(start_point.as_deref()).await?;
        let remote_tracking = match start_point.as_deref() {
            Some(spec) if !args.track => start_point_is_remote_tracking(spec).await?,
            _ => false,
        };
        let clean_status =
            switch::ensure_switch_clean_or_force(args.force, target_commit, output).await;
        map_switch_preflight(clean_status)?;

        // `-B <current-branch>` is legal in Git: it re-points the checked-out
        // branch at the start point (default HEAD) and prints "Switched to a
        // new branch". Refusing it broke the extremely common
        // `git checkout -B main` reset idiom used as test setup (issue #522
        // scenario 1: "local changes would be overwritten" cascades), so the
        // same-branch case falls through to the ordinary reset+switch path.
        reset_and_switch_branch(&new_branch, target_commit, &silent_child_output(output)).await?;
        maybe_set_startpoint_upstream(
            &new_branch,
            start_point.as_deref(),
            args.track,
            remote_tracking,
            &silent_child_output(output),
        )
        .await?;
        let commit = target_commit.to_string();
        return Ok(CheckoutOutput {
            action: "create".to_string(),
            previous_branch,
            previous_commit,
            branch: Some(new_branch),
            short_commit: Some(short_oid(&commit)),
            commit: Some(commit),
            switched: true,
            created: true,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            restore: None,
        });
    }

    let target_commit = if let Some(ref branch_name) = args.branch {
        // PM-21a: a `refs/heads/<name>` symbolic ref resolves to its (one-level)
        // target's commit; the entity-branch decision below stays unchanged, so
        // such a name still checks out detached.
        if let Some(branch) = Branch::find_branch_or_symref_result(branch_name, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
        {
            Some(branch.commit)
        } else {
            match get_commit_base_typed(branch_name).await {
                Ok(commit) => Some(commit),
                // Genuine short-object-name ambiguity is a revision error, not a
                // pathspec: only a revision that truly does not resolve falls
                // through to the pathspec-style `InvalidObjectName` diagnostic.
                Err(CommitBaseError::Ambiguous { name, candidates }) => {
                    return Err(CheckoutError::DelegatedCli(ambiguous_short_oid_error(
                        &name,
                        &candidates,
                    )));
                }
                Err(_) => crate::internal::object_format::parse_repo_oid(branch_name).ok(),
            }
        }
    } else {
        None
    };

    let is_existing_local_branch = match args.branch.as_deref() {
        Some(target_branch) => Branch::find_branch_result(target_branch, None)
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve checkout target", error))?
            .is_some(),
        None => false,
    };

    let clean_status = if args.force {
        // `-f` discards local modifications to tracked files — `restore_to_commit`
        // overwrites them below. We deliberately do NOT skip the whole gate:
        // `ensure_clean_status*` returns only the first problem, so we still run
        // the untracked-overwrite check independently to avoid silently clobbering
        // an untracked file the target would write over.
        match target_commit {
            Some(target_commit) => switch::ensure_no_untracked_overwrite(target_commit),
            None => Ok(()),
        }
    } else if previous_commit.is_none() && !args.detach && is_existing_local_branch {
        // ADR-I676-01: on an unborn orphan branch returning to an existing attached
        // local branch, reject any untracked overwrite first (`LBR-CONFLICT-002`),
        // then skip the shared dirty check only when the index and tracked
        // worktree already match the target commit identically.
        match target_commit {
            Some(target_commit) => match switch::ensure_no_untracked_overwrite(target_commit) {
                Err(err) => Err(err),
                Ok(()) => match unborn_index_and_worktree_match_commit(target_commit) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        switch::ensure_clean_status_for_commit(target_commit, output).await
                    }
                    Err(err) => Err(err),
                },
            },
            None => switch::ensure_clean_status(output).await,
        }
    } else {
        match target_commit {
            Some(target_commit) => {
                switch::ensure_clean_status_for_commit(target_commit, output).await
            }
            None => switch::ensure_clean_status(output).await,
        }
    };

    match clean_status {
        Ok(()) => {}
        Err(switch::SwitchError::DirtyUnstaged) => {
            return Err(CheckoutError::DirtyUnstaged);
        }
        Err(switch::SwitchError::DirtyUncommitted) => {
            return Err(CheckoutError::DirtyUncommitted);
        }
        Err(switch::SwitchError::UntrackedOverwrite(path)) => {
            return Err(CheckoutError::UntrackedOverwrite(path));
        }
        Err(err) => return Err(CheckoutError::DelegatedCli(CliError::from(err))),
    }

    match args.branch {
        Some(target_branch) => {
            let is_branch = is_existing_local_branch;
            match target_commit {
                // `--detach` forces the detach path even for a branch name.
                Some(commit_id) if !is_branch || args.detach => {
                    checkout_detached(
                        target_branch,
                        commit_id,
                        previous_branch,
                        previous_commit,
                        output,
                    )
                    .await
                }
                None => Err(CheckoutError::InvalidObjectName(target_branch)),
                _ => {
                    check_and_switch_branch(
                        &target_branch,
                        previous_branch,
                        previous_commit,
                        output,
                        args.ignore_other_worktrees,
                    )
                    .await
                }
            }
        }
        None => show_current_branch(previous_branch, previous_commit).await,
    }
}

/// Returns `true` when the repository's index and tracked working tree already
/// match `target_commit` identically (no staged diff vs `target_commit`, no
/// unmerged or intent-to-add index entries, and no tracked worktree changes or
/// deletions).
///
/// Used exclusively by `checkout` when returning from an unborn orphan branch
/// to an existing attached local branch (issues/676, ADR-I676-01).
fn unborn_index_and_worktree_match_commit(
    target_commit: ObjectHash,
) -> Result<bool, switch::SwitchError> {
    let index_path = crate::utils::path::try_index()
        .map_err(|err| switch::SwitchError::StatusCheck(err.to_string()))?;
    let index = git_internal::internal::index::Index::load(&index_path)
        .map_err(|err| switch::SwitchError::StatusCheck(err.to_string()))?;
    if !index.tracked_entries(1).is_empty()
        || !index.tracked_entries(2).is_empty()
        || !index.tracked_entries(3).is_empty()
        || index
            .tracked_entries(0)
            .iter()
            .any(|entry| entry.flags.intent_to_add)
    {
        return Ok(false);
    }

    let target_tree = crate::command::status::load_head_tree_snapshot(&target_commit)
        .map_err(|err| switch::SwitchError::StatusCheck(err.to_string()))?;
    if !crate::command::status::changes_to_be_committed_with_head(&index, Some(&target_tree))
        .is_empty()
    {
        return Ok(false);
    }

    let unstaged = crate::command::status::changes_to_be_staged()
        .map_err(|err| switch::SwitchError::StatusCheck(err.to_string()))?;
    Ok(unstaged.deleted.is_empty() && unstaged.modified.is_empty())
}

/// Git's `checkout <token>` disambiguation (issues/522): a token that resolves
/// to no revision but matches an index entry is a PATHSPEC, so
/// `checkout <path>` restores that path from the index instead of failing as an
/// unresolvable branch. A token that DOES resolve keeps the branch meaning
/// (Git prefers the branch and reports the dual meaning separately).
async fn disambiguate_path_argument(args: &mut CheckoutArgs) {
    if !args.pathspec.is_empty()
        || !args.trailing_paths.is_empty()
        || args.detach
        || args.new_branch.is_some()
        || args.force_new_branch.is_some()
        || args.orphan_branch.is_some()
    {
        return;
    }
    let Some(token) = args.branch.clone() else {
        return;
    };
    // `-` is the previous-checkout-target shorthand, never a path.
    if token == "-" || token.is_empty() {
        return;
    }
    if crate::utils::util::resolve_object_spec_typed(&token)
        .await
        .is_ok()
    {
        return;
    }
    if !index_matches_path(&token) {
        return;
    }
    args.branch = None;
    args.pathspec = vec![token];
}

/// Whether `token` names an index entry (exactly, or as a directory prefix),
/// including unmerged conflict stages (1..=3).
fn index_matches_path(token: &str) -> bool {
    let Ok(index) = git_internal::internal::index::Index::load(crate::utils::path::index()) else {
        return false;
    };
    let prefix = format!("{}/", token.trim_end_matches('/'));
    (0..=3).any(|stage| {
        index
            .tracked_entries(stage)
            .into_iter()
            .any(|entry| entry.name == token || entry.name.starts_with(&prefix))
    })
}

async fn restore_checkout_paths(args: CheckoutArgs) -> Result<CheckoutOutput, CheckoutError> {
    if args.new_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("-b".to_string()));
    }
    if args.force_new_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("-B".to_string()));
    }
    if args.orphan_branch.is_some() {
        return Err(CheckoutError::InvalidPathMode("--orphan".to_string()));
    }
    if args.ours || args.theirs {
        let flag = if args.ours { "--ours" } else { "--theirs" };
        if args.patch {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!(
                    "options '{flag}' and '--patch' cannot be used together"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.branch.is_some() {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!("'{flag}' cannot be used with a tree-ish"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
        if args.detach {
            return Err(CheckoutError::DelegatedCli(
                CliError::command_usage(format!("'{flag}' cannot be used with '--detach'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            ));
        }
    }

    if args.patch {
        let previous_branch = current_branch_result().await?;
        let previous_commit = current_commit_string().await?;
        run_checkout_patch(
            args.branch,
            args.pathspec,
            !args.no_auto_advance,
            args.unified.unwrap_or(3),
            args.inter_hunk_context.unwrap_or(0),
        )
        .await
        .map_err(CheckoutError::DelegatedCli)?;
        let was_detached = previous_branch.is_none();
        return Ok(CheckoutOutput {
            action: "restore-paths".to_string(),
            previous_branch: previous_branch.clone(),
            previous_commit: previous_commit.clone(),
            branch: previous_branch,
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: false,
            detached: was_detached,
            tracking: None,
            restore: None,
        });
    }

    let previous_branch = current_branch_result().await?;
    let previous_commit = current_commit_string().await?;
    // Pass the tree-ish source through to `restore`, which resolves branches,
    // commits, lightweight tags, and annotated tags (peeled to their target
    // commit/tree) for both overlay and `--no-overlay` path checkouts (CSR-05).
    let source = args.branch;
    let overlay = !args.no_overlay;
    let restore_args = RestoreArgs {
        overlay,
        no_overlay: args.no_overlay,
        ours: args.ours,
        theirs: args.theirs,
        ignore_unmerged: false,
        merge: false,
        conflict: None,
        worktree: true,
        staged: source.is_some(),
        source,
        pathspec: args.pathspec,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        no_progress: false,
    };
    let restore = restore::execute_to_output(restore_args)
        .await
        .map_err(CheckoutError::DelegatedCli)?;
    let was_detached = previous_branch.is_none();

    Ok(CheckoutOutput {
        action: "restore-paths".to_string(),
        previous_branch: previous_branch.clone(),
        previous_commit: previous_commit.clone(),
        branch: previous_branch,
        commit: previous_commit.clone(),
        short_commit: previous_commit.as_deref().map(short_oid),
        switched: false,
        created: false,
        pulled: false,
        already_on: false,
        detached: was_detached,
        tracking: None,
        restore: Some(restore),
    })
}

struct CheckoutPatchCandidate {
    file: crate::internal::patch_mode::FileDiff,
    wt_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
}

fn checkout_patch_mode_bits(mode: git_internal::internal::object::tree::TreeItemMode) -> u32 {
    use git_internal::internal::object::tree::TreeItemMode;
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_checkout_patch_header(
    path: &str,
    old_hash: Option<&ObjectHash>,
    new_hash: Option<&ObjectHash>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    added: bool,
    deleted: bool,
    binary: bool,
) -> String {
    let mut header = format!("diff --git a/{path} b/{path}\n");
    if added {
        header.push_str(&format!(
            "new file mode {:06o}\n",
            new_mode.unwrap_or(0o100644)
        ));
    } else if deleted {
        header.push_str(&format!(
            "deleted file mode {:06o}\n",
            old_mode.unwrap_or(0o100644)
        ));
    } else if let (Some(om), Some(nm)) = (old_mode, new_mode)
        && om != nm
    {
        header.push_str(&format!("old mode {om:06o}\nnew mode {nm:06o}\n"));
    }
    let old_short = old_hash
        .map(|h| short_oid(&h.to_string()))
        .unwrap_or_else(|| "0000000".to_string());
    let new_short = new_hash
        .map(|h| short_oid(&h.to_string()))
        .unwrap_or_else(|| "0000000".to_string());
    if !added && !deleted && old_mode == new_mode {
        header.push_str(&format!(
            "index {old_short}..{new_short} {:06o}\n",
            new_mode.or(old_mode).unwrap_or(0o100644)
        ));
    } else {
        header.push_str(&format!("index {old_short}..{new_short}\n"));
    }
    if binary {
        header.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
        return header;
    }
    if added {
        header.push_str(&format!("--- /dev/null\n+++ b/{path}\n"));
    } else if deleted {
        header.push_str(&format!("--- a/{path}\n+++ /dev/null\n"));
    } else {
        header.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    }
    header
}

#[allow(clippy::too_many_arguments)]
fn build_checkout_patch_candidate(
    path: &str,
    diff_old_bytes: Vec<u8>,
    diff_new_bytes: Vec<u8>,
    wt_bytes: Vec<u8>,
    index_bytes: Vec<u8>,
    diff_old_mode: Option<u32>,
    diff_new_mode: Option<u32>,
    diff_old_hash: Option<ObjectHash>,
    diff_new_hash: Option<ObjectHash>,
    added: bool,
    deleted: bool,
    context: usize,
    inter_hunk_context: usize,
) -> CliResult<Option<CheckoutPatchCandidate>> {
    use crate::{
        command::diff::{DiffAlgorithm, compute_unified_hunks_with_inter_hunk_context},
        internal::patch_mode::{FileDiff, parse_unified_diff},
    };

    let binary = diff_old_bytes.iter().take(8000).any(|&b| b == 0)
        || diff_new_bytes.iter().take(8000).any(|&b| b == 0);
    let header = build_checkout_patch_header(
        path,
        diff_old_hash.as_ref(),
        diff_new_hash.as_ref(),
        diff_old_mode,
        diff_new_mode,
        added,
        deleted,
        binary,
    );
    if binary {
        return Ok(Some(CheckoutPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode: diff_old_mode,
                new_mode: diff_new_mode,
                added,
                deleted,
                mode_change: diff_old_mode
                    .zip(diff_new_mode)
                    .is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            wt_bytes,
            index_bytes,
        }));
    }
    let old_text = String::from_utf8(diff_old_bytes).ok();
    let new_text = String::from_utf8(diff_new_bytes).ok();
    let (Some(old_text), Some(new_text)) = (old_text, new_text) else {
        return Ok(Some(CheckoutPatchCandidate {
            file: FileDiff {
                path: path.to_string(),
                header,
                old_mode: diff_old_mode,
                new_mode: diff_new_mode,
                added,
                deleted,
                mode_change: diff_old_mode
                    .zip(diff_new_mode)
                    .is_some_and(|(a, b)| a != b)
                    && !added
                    && !deleted,
                binary: true,
                hunks: Vec::new(),
            },
            wt_bytes,
            index_bytes,
        }));
    };
    let hunk_body = if old_text == new_text {
        String::new()
    } else {
        compute_unified_hunks_with_inter_hunk_context(
            &old_text,
            &new_text,
            context,
            inter_hunk_context,
            &DiffAlgorithm::Myers,
        )
    };
    if hunk_body.is_empty()
        && !added
        && !deleted
        && diff_old_mode.zip(diff_new_mode).is_none_or(|(a, b)| a == b)
    {
        return Ok(None);
    }
    let mut patch = header;
    patch.push_str(&hunk_body);
    let mut files = parse_unified_diff(&patch).map_err(|source| {
        CliError::fatal(format!("failed to parse patch for '{path}': {source}"))
            .with_stable_code(StableErrorCode::InternalInvariant)
    })?;
    let Some(mut file) = files.pop() else {
        return Ok(None);
    };
    // Preserve the exact repository-relative path (including spaces) instead of
    // relying on space-delimited `diff --git a/... b/...` header tokenization.
    file.path = path.to_string();
    Ok(Some(CheckoutPatchCandidate {
        file,
        wt_bytes,
        index_bytes,
    }))
}

async fn run_checkout_patch(
    source: Option<String>,
    pathspec: Vec<String>,
    auto_advance: bool,
    context: usize,
    inter_hunk_context: usize,
) -> CliResult<()> {
    use std::{
        collections::{BTreeMap, BTreeSet},
        env, fs, io,
        path::Path,
    };

    use git_internal::internal::{
        index::{Index, IndexEntry},
        object::{blob::Blob, tree::Tree},
    };

    use crate::{
        internal::patch_mode::{
            FileDiff, HunkUse, PatchApplyMode, PatchSessionKind, SessionOptions,
            apply_selected_hunks_to_blob, run_session_with,
        },
        utils::{
            object_ext::{BlobExt, TreeExt},
            path,
            pathspec::PathspecSet,
            util,
        },
    };

    if let Head::Branch(current_branch) = Head::current_result()
        .await
        .map_err(|error| CliError::from(map_checkout_branch_store_error("resolve HEAD", error)))?
        && is_ai_managed_branch(&current_branch)
    {
        return Err(CliError::from(CheckoutError::CheckingOutBranchBlocked(
            current_branch,
        )));
    }

    if let Some(src) = source.as_deref()
        && crate::internal::branch::is_locked_revision(src)
    {
        return Err(CliError::from(CheckoutError::CheckingOutBranchBlocked(
            src.to_string(),
        )));
    }

    let workdir = util::try_working_dir().map_err(|_| {
        CliError::fatal("failed to locate repository working tree")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let current_dir = env::current_dir().map_err(|_| {
        CliError::fatal("failed to read current working directory")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let ignore_case = crate::utils::path_case::effective_ignore_case()
        .await
        .map_err(|_| {
            CliError::fatal("failed to read core.ignorecase")
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let pathspecs = PathspecSet::from_workdir_with_default_icase(
        &pathspec,
        &current_dir,
        &workdir,
        ignore_case,
    )
    .map_err(|err| {
        CliError::command_usage(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let index_path = path::index();
    let mut index = Index::load(&index_path).map_err(|_| {
        CliError::fatal("failed to read repository index")
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let update_index = source.is_some();
    let is_head_source = source.as_deref() == Some("HEAD");
    let use_reverse_diff = source.is_none() || is_head_source;

    let mut target_map: BTreeMap<String, (ObjectHash, u32)> = BTreeMap::new();
    let mut names: BTreeSet<String> = BTreeSet::new();

    if let Some(src) = source.as_deref() {
        let tree_id = util::resolve_tree_ish_typed(src)
            .await
            .map_err(|_| CliError::from(CheckoutError::InvalidObjectName(src.to_string())))?;
        let tree = load_object::<Tree>(&tree_id).map_err(|_| {
            CliError::fatal(format!("failed to load tree object for '{src}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let items = tree.get_plain_items_with_mode().map_err(|_| {
            CliError::fatal(format!("failed to read tree entries for '{src}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        for (rel_path, hash, mode) in items {
            let Some(name) = rel_path.to_str().map(str::to_string) else {
                continue;
            };
            if pathspecs.is_empty() || pathspecs.matches_path(Path::new(&name)) {
                names.insert(name.clone());
                target_map.insert(name, (hash, checkout_patch_mode_bits(mode)));
            }
        }
    } else {
        for entry in index.tracked_entries(0) {
            if pathspecs.is_empty() || pathspecs.matches_path(Path::new(&entry.name)) {
                names.insert(entry.name.clone());
                target_map.insert(entry.name.clone(), (entry.hash, entry.mode));
            }
        }
    }

    let mut candidates = Vec::new();
    for name in names {
        let Some((target_hash, target_mode_bits)) = target_map.get(&name).copied() else {
            continue;
        };
        let target_bytes = load_object::<Blob>(&target_hash)
            .map_err(|_| {
                CliError::fatal(format!("failed to read blob for '{name}'"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?
            .data;
        let abs = workdir.join(&name);
        let wt_exists = abs.exists();
        let wt_bytes = if wt_exists {
            fs::read(&abs).map_err(|_| {
                CliError::fatal(format!("failed to read working tree file '{name}'"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        } else {
            Vec::new()
        };
        let index_entry = index.get(&name, 0);
        let index_bytes = match index_entry {
            Some(entry) => {
                load_object::<Blob>(&entry.hash)
                    .map_err(|_| {
                        CliError::fatal(format!("failed to read index blob for '{name}'"))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?
                    .data
            }
            None => Vec::new(),
        };
        if wt_exists
            && wt_bytes == target_bytes
            && (!update_index
                || index_entry.is_some_and(|e| e.hash == target_hash && e.mode == target_mode_bits))
        {
            continue;
        }
        let target_mode = Some(target_mode_bits);
        let wt_mode = wt_exists.then_some(target_mode_bits);
        let wt_hash = wt_exists.then(|| Blob::from_content_bytes(wt_bytes.clone()).id);
        let candidate = if use_reverse_diff {
            build_checkout_patch_candidate(
                &name,
                target_bytes,
                wt_bytes.clone(),
                wt_bytes,
                index_bytes,
                target_mode,
                wt_mode,
                Some(target_hash),
                wt_hash,
                false,
                !wt_exists,
                context,
                inter_hunk_context,
            )?
        } else {
            build_checkout_patch_candidate(
                &name,
                wt_bytes.clone(),
                target_bytes,
                wt_bytes,
                index_bytes,
                wt_mode,
                target_mode,
                wt_hash,
                Some(target_hash),
                !wt_exists,
                false,
                context,
                inter_hunk_context,
            )?
        };
        if let Some(candidate) = candidate {
            candidates.push(candidate);
        }
    }

    let session_kind = if use_reverse_diff {
        PatchSessionKind::DiscardWorktree
    } else {
        PatchSessionKind::ApplyToWorktree
    };
    let apply_mode = if use_reverse_diff {
        PatchApplyMode::ResetHead
    } else {
        PatchApplyMode::Stage
    };

    let mut session_files: Vec<FileDiff> = candidates.iter().map(|c| c.file.clone()).collect();
    let editor = crate::command::editor::resolve_editor().await;
    let storage_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let edit_path = storage_path.join("ADD_EDIT.patch");
    let index_blobs = candidates.iter().map(|c| c.wt_bytes.clone()).collect();
    {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut stdout = io::stdout();
        run_session_with(
            &mut session_files,
            &mut input,
            &mut stdout,
            SessionOptions {
                auto_advance,
                editor,
                edit_path: Some(edit_path.clone()),
                index_blobs,
                kind: session_kind,
            },
        )
        .map_err(|source| {
            CliError::fatal(format!("failed to read patch-mode input: {source}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let _ = fs::remove_file(&edit_path);
    }

    let mut pending = Vec::new();
    for (i, file) in session_files.iter().enumerate() {
        let decided = file
            .hunks
            .iter()
            .any(|hunk| hunk.use_decision == HunkUse::Use);
        if !decided {
            continue;
        }
        let wt_applied = apply_selected_hunks_to_blob(&candidates[i].wt_bytes, file, apply_mode)
            .map_err(|source| {
                CliError::fatal(source.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?;
        let idx_applied = if update_index {
            Some(
                apply_selected_hunks_to_blob(&candidates[i].index_bytes, file, apply_mode)
                    .map_err(|source| {
                        CliError::fatal(source.to_string())
                            .with_stable_code(StableErrorCode::RepoStateInvalid)
                    })?,
            )
        } else {
            None
        };
        pending.push((file.path.clone(), wt_applied, idx_applied));
    }

    if pending.is_empty() {
        return Ok(());
    }

    // Preflight every destination path before mutating the index or worktree so
    // symlink ancestors/leaves or escaping components fail closed with zero writes.
    let mut validated_targets = Vec::with_capacity(pending.len());
    for (rel_path, wt_applied, idx_applied) in pending {
        let abs = validate_checkout_patch_worktree_path(&workdir, &rel_path)?;
        validated_targets.push((rel_path, abs, wt_applied, idx_applied));
    }

    for (rel_path, _abs, wt_applied, idx_applied) in validated_targets {
        if let Some(applied) = idx_applied {
            match &applied.bytes {
                None => {
                    index.remove(&rel_path, 0);
                }
                Some(bytes) => {
                    let blob = Blob::from_content_bytes(bytes.clone());
                    blob.try_save().map_err(|source| {
                        CliError::fatal(format!("failed to save blob for '{rel_path}': {source}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                    let mut entry = IndexEntry::new_from_blob(
                        rel_path.clone(),
                        blob.id,
                        blob.data.len() as u32,
                    );
                    if let Some(mode) = applied.mode {
                        entry.mode = mode;
                    }
                    crate::utils::index_ext::update_preserving_flags(&mut index, entry);
                }
            }
        }
        match &wt_applied.bytes {
            None => {
                remove_checkout_patch_file_nofollow(&workdir, &rel_path)?;
            }
            Some(bytes) => {
                write_checkout_patch_file_nofollow(&workdir, &rel_path, bytes)?;
            }
        }
    }

    if update_index {
        index.save(&index_path).map_err(|_| {
            CliError::fatal("failed to save repository index")
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    Ok(())
}

fn validate_checkout_patch_worktree_path(
    workdir: &std::path::Path,
    rel_path: &str,
) -> CliResult<std::path::PathBuf> {
    use std::{fs, io, path::Component};

    let rel = std::path::Path::new(rel_path);
    let mut current = workdir.to_path_buf();
    let mut saw_normal = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                if !saw_normal && part.to_string_lossy().eq_ignore_ascii_case(".libra") {
                    return Err(CliError::fatal(format!(
                        "refusing to write inside repository metadata '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                saw_normal = true;
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(CliError::fatal(format!(
                                "refusing to write through symbolic link '{rel_path}'"
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed));
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => {
                        return Err(CliError::fatal(format!(
                            "failed to inspect working tree path '{rel_path}'"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
            }
            _ => {
                return Err(CliError::fatal(format!(
                    "refusing to write invalid worktree path '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
    }
    if !saw_normal {
        return Err(CliError::fatal(format!(
            "refusing to write invalid worktree path '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(current)
}

#[cfg(unix)]
fn open_checkout_patch_parent_fd(
    workdir: &std::path::Path,
    rel_path: &str,
    create_parents: bool,
) -> CliResult<Option<(std::os::fd::OwnedFd, std::ffi::CString)>> {
    use std::{
        ffi::CString,
        io,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        },
        path::Component,
    };

    let components: Vec<CString> = std::path::Path::new(rel_path)
        .components()
        .map(|comp| match comp {
            Component::Normal(part) => CString::new(part.as_bytes()).map_err(|_| {
                CliError::fatal(format!(
                    "refusing to write invalid worktree path '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            }),
            _ => Err(CliError::fatal(format!(
                "refusing to write invalid worktree path '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        })
        .collect::<CliResult<Vec<_>>>()?;
    if components.is_empty()
        || components[0]
            .to_string_lossy()
            .eq_ignore_ascii_case(".libra")
    {
        return Err(CliError::fatal(format!(
            "refusing to write inside repository metadata '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    let workdir_c = CString::new(workdir.as_os_str().as_bytes()).map_err(|_| {
        CliError::fatal("invalid working tree path").with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    // SAFETY: `workdir_c` is a valid NUL-terminated path string; returned fd is
    // checked for >= 0 before wrapping in `OwnedFd`.
    let root_raw = unsafe {
        libc::open(
            workdir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_raw < 0 {
        return Err(CliError::fatal(format!(
            "failed to open working tree directory for '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let mut dir_fd = unsafe { OwnedFd::from_raw_fd(root_raw) };
    let (leaf, parents) = components
        .split_last()
        .ok_or_else(|| CliError::fatal(format!("invalid worktree path '{rel_path}'")))?;

    for parent in parents {
        if create_parents {
            // SAFETY: `dir_fd` is an open directory fd and `parent` is a valid CString.
            let mk = unsafe { libc::mkdirat(dir_fd.as_raw_fd(), parent.as_ptr(), 0o777) };
            if mk != 0 {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::AlreadyExists {
                    return Err(CliError::fatal(format!(
                        "failed to create parent directory for '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        // SAFETY: `dir_fd` is an open directory fd and `parent` is a valid CString.
        // `O_DIRECTORY | O_NOFOLLOW` refuses any symlink component atomically.
        let next_raw = unsafe {
            libc::openat(
                dir_fd.as_raw_fd(),
                parent.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            if !create_parents && err.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(CliError::fatal(format!(
                "refusing to traverse non-directory or symbolic link for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        dir_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
    }

    Ok(Some((dir_fd, leaf.clone())))
}

fn remove_checkout_patch_file_nofollow(workdir: &std::path::Path, rel_path: &str) -> CliResult<()> {
    #[cfg(unix)]
    {
        use std::{io, os::fd::AsRawFd};

        let Some((parent_fd, leaf)) = open_checkout_patch_parent_fd(workdir, rel_path, false)?
        else {
            return Ok(());
        };
        // SAFETY: `parent_fd` is an open directory fd anchored to `workdir` with
        // every ancestor verified `O_DIRECTORY | O_NOFOLLOW`; `leaf` is a CString.
        let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), leaf.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            fs::{self, OpenOptions},
            io,
            os::windows::fs::{MetadataExt, OpenOptionsExt},
        };

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        let (_pinned_dirs, abs) = pin_windows_checkout_patch_ancestors(workdir, rel_path, false)?;
        let handle = match OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&abs)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => {
                return Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        };
        let meta = handle.metadata().map_err(|_| {
            CliError::fatal(format!("failed to inspect '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(
                CliError::fatal(format!("refusing to remove symbolic link '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        drop(handle);
        match fs::remove_file(&abs) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(CliError::fatal(format!("failed to remove '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (workdir, rel_path);
        Err(
            CliError::fatal("safe no-follow worktree deletion is unsupported on this platform")
                .with_stable_code(StableErrorCode::Unsupported),
        )
    }
}

#[cfg(windows)]
fn pin_windows_checkout_patch_ancestors(
    workdir: &std::path::Path,
    rel_path: &str,
    create_parents: bool,
) -> CliResult<(Vec<std::fs::File>, std::path::PathBuf)> {
    use std::{
        fs::{self, OpenOptions},
        io,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
        path::Component,
    };

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    const FILE_SHARE_READ_WRITE: u32 = 0x0000_0001 | 0x0000_0002;

    let parts: Vec<&std::ffi::OsStr> = std::path::Path::new(rel_path)
        .components()
        .map(|comp| match comp {
            Component::Normal(part) => Ok(part),
            _ => Err(CliError::fatal(format!(
                "refusing to write invalid worktree path '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        })
        .collect::<CliResult<Vec<_>>>()?;
    if parts.is_empty() || parts[0].to_string_lossy().eq_ignore_ascii_case(".libra") {
        return Err(CliError::fatal(format!(
            "refusing to write inside repository metadata '{rel_path}'"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    let (leaf, parents) = parts
        .split_last()
        .ok_or_else(|| CliError::fatal(format!("invalid worktree path '{rel_path}'")))?;

    let mut pinned = Vec::with_capacity(parents.len());
    let mut cur = workdir.to_path_buf();
    for parent in parents {
        cur.push(parent);
        if create_parents {
            match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(_) => {
                    return Err(CliError::fatal(format!(
                        "failed to create parent directory for '{rel_path}'"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        // Open without FILE_SHARE_DELETE so this verified ancestor directory
        // cannot be renamed/swapped for a junction while the handle is held.
        let dir_handle = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&cur)
            .map_err(|_| {
                CliError::fatal(format!(
                    "refusing to traverse non-directory or symbolic link for '{rel_path}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        let meta = dir_handle.metadata().map_err(|_| {
            CliError::fatal(format!(
                "failed to inspect parent directory for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(CliError::fatal(format!(
                "refusing to traverse non-directory or symbolic link for '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        pinned.push(dir_handle);
    }
    cur.push(leaf);
    Ok((pinned, cur))
}

fn write_checkout_patch_file_nofollow(
    workdir: &std::path::Path,
    rel_path: &str,
    bytes: &[u8],
) -> CliResult<()> {
    #[cfg(unix)]
    {
        use std::{
            fs::File,
            io::Write,
            os::fd::{AsRawFd, FromRawFd},
        };

        let (parent_fd, leaf) = open_checkout_patch_parent_fd(workdir, rel_path, true)?
            .ok_or_else(|| {
                CliError::fatal(format!("failed to open parent directory for '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        // SAFETY: `parent_fd` is an open directory fd anchored to `workdir` with
        // every ancestor verified `O_DIRECTORY | O_NOFOLLOW`; `O_NOFOLLOW` on
        // the leaf refuses symlink targets atomically.
        let raw_fd = unsafe {
            libc::openat(
                parent_fd.as_raw_fd(),
                leaf.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o666,
            )
        };
        if raw_fd < 0 {
            return Err(
                CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
        let mut file = unsafe { File::from_raw_fd(raw_fd) };
        file.write_all(bytes).map_err(|_| {
            CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::{
            fs::OpenOptions,
            io::Write,
            os::windows::fs::{MetadataExt, OpenOptionsExt},
        };

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

        // Pin every ancestor handle (without FILE_SHARE_DELETE) so no parent
        // directory can be swapped for a junction while we open and write.
        let (_pinned_dirs, abs) = pin_windows_checkout_patch_ancestors(workdir, rel_path, true)?;
        // Open WITHOUT truncate first + WITH FILE_FLAG_OPEN_REPARSE_POINT so a
        // symlink/reparse point is never followed or truncated.
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&abs)
            .map_err(|_| {
                CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        let meta = file.metadata().map_err(|_| {
            CliError::fatal(format!("failed to inspect working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return Err(CliError::fatal(format!(
                "refusing to write through symbolic link '{rel_path}'"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        file.set_len(0).map_err(|_| {
            CliError::fatal(format!("failed to truncate working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        file.write_all(bytes).map_err(|_| {
            CliError::fatal(format!("failed to write working tree file '{rel_path}'"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (workdir, rel_path, bytes);
        Err(
            CliError::fatal("safe no-follow worktree write is unsupported on this platform")
                .with_stable_code(StableErrorCode::Unsupported),
        )
    }
}

fn map_checkout_branch_store_error(context: &str, error: BranchStoreError) -> CheckoutError {
    match error {
        BranchStoreError::Query(detail) => CheckoutError::BranchStoreRead {
            context: context.to_string(),
            detail,
        },
        other => CheckoutError::BranchStoreCorrupt {
            context: context.to_string(),
            detail: other.to_string(),
        },
    }
}

fn map_switch_preflight(result: Result<(), switch::SwitchError>) -> Result<(), CheckoutError> {
    result.map_err(map_switch_error)
}

fn map_switch_error(err: switch::SwitchError) -> CheckoutError {
    match err {
        switch::SwitchError::DirtyUnstaged => CheckoutError::DirtyUnstaged,
        switch::SwitchError::DirtyUncommitted => CheckoutError::DirtyUncommitted,
        switch::SwitchError::UntrackedOverwrite(path) => CheckoutError::UntrackedOverwrite(path),
        err => CheckoutError::DelegatedCli(CliError::from(err)),
    }
}

pub async fn get_current_branch() -> Option<String> {
    match current_branch_result().await {
        Ok(branch) => branch,
        Err(error) => {
            tracing::error!("failed to resolve current checkout branch: {error}");
            None
        }
    }
}

async fn current_branch_result() -> Result<Option<String>, CheckoutError> {
    match Head::current_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve HEAD", error))?
    {
        Head::Detached(_) => Ok(None),
        Head::Branch(name) => Ok(Some(name)),
    }
}

async fn current_commit_string() -> Result<Option<String>, CheckoutError> {
    Head::current_commit_result()
        .await
        .map(|commit| commit.map(|hash| hash.to_string()))
        .map_err(|error| CheckoutError::BranchStoreCorrupt {
            context: "resolve HEAD commit".to_string(),
            detail: error.to_string(),
        })
}

pub async fn switch_branch(branch_name: &str) -> CliResult<()> {
    switch_branch_with_output(branch_name, &OutputConfig::default(), false)
        .await
        .map(|_| ())
        .map_err(CliError::from)
}

async fn switch_branch_with_output(
    branch_name: &str,
    output: &OutputConfig,
    ignore_other_worktrees: bool,
) -> Result<ObjectHash, CheckoutError> {
    if is_ai_managed_branch(branch_name) {
        return Err(CheckoutError::SwitchingToBranchBlocked(
            branch_name.to_string(),
        ));
    }
    // Part C W0 (§C.11): refuse a branch already checked out in another
    // worktree (branches are SHARED, so both worktrees would move the same
    // pointer). Unlike Git, `--ignore-other-worktrees` does NOT bypass this in a
    // multi-worktree repo (intentionally-different): Libra never allows the same
    // branch checked out in two worktrees. `branch_checked_out_elsewhere` only
    // returns Some when a real collision exists, so single-worktree repos are
    // unaffected and the flag is a silent no-op there.
    let checked_out = Head::branch_checked_out_elsewhere_result(branch_name)
        .await
        .map_err(|error| {
            CheckoutError::DelegatedCli(
                crate::utils::error::CliError::fatal(format!(
                    "cannot determine whether branch '{branch_name}' is checked out in another \
                     worktree: {error}"
                ))
                .with_stable_code(crate::utils::error::StableErrorCode::RepoCorrupt),
            )
        })?;
    if let Some(other) = checked_out {
        let hint = if ignore_other_worktrees {
            "Libra does not honor --ignore-other-worktrees (it never allows the same branch \
             checked out in two worktrees): check out a different branch, or use --detach; \
             if the recorded owner looks stale, inspect it with `libra worktree doctor` and \
             settle the registry with `libra worktree repair --confirm`"
        } else {
            "check out a different branch, or use --detach"
        };
        return Err(CheckoutError::DelegatedCli(
            crate::utils::error::CliError::fatal(format!(
                "branch '{branch_name}' is already checked out at worktree '{other}'"
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::ConflictOperationBlocked)
            .with_hint(hint),
        ));
    }
    let target_branch = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
        .ok_or_else(|| CheckoutError::BranchNotFound(branch_name.to_string()))?;
    let target_commit = target_branch.commit;
    switch::checkout_to_branch(
        branch_name.to_string(),
        target_commit,
        output,
        ignore_other_worktrees,
    )
    .await
    .map_err(map_switch_error)
}

async fn create_and_switch_new_branch(
    new_branch: &str,
    start_point: Option<String>,
    track: bool,
    output: &OutputConfig,
) -> Result<ObjectHash, CheckoutError> {
    // Resolve remote-tracking start points before touching the ref database so
    // a corrupt/ambiguous row cannot leave a branch or upstream behind.
    let remote_tracking = match start_point.as_deref() {
        Some(spec) if !track => start_point_is_remote_tracking(spec).await?,
        _ => false,
    };
    branch::create_branch_safe(new_branch.to_string(), start_point.clone())
        .await
        .map_err(CheckoutError::DelegatedCli)?;
    let result = async {
        maybe_set_startpoint_upstream(
            new_branch,
            start_point.as_deref(),
            track,
            remote_tracking,
            output,
        )
        .await?;
        // A freshly created branch cannot be checked out elsewhere.
        switch_branch_with_output(new_branch, output, true).await
    }
    .await;
    if result.is_err()
        && !matches!(
            Head::current_result().await,
            Ok(Head::Branch(name)) if name == new_branch
        )
    {
        let _ = Branch::delete_branch_result(new_branch, None).await;
    }
    result
}

/// Git's `branch.autoSetupMerge` default: creating a branch from an existing
/// remote-tracking start point configures upstream tracking. An explicit
/// `--track` additionally tracks a local-branch start point; tags and raw
/// commits are left alone.
async fn maybe_set_startpoint_upstream(
    new_branch: &str,
    start_point: Option<&str>,
    track: bool,
    remote_tracking: bool,
    output: &OutputConfig,
) -> Result<(), CheckoutError> {
    let Some(spec) = start_point else {
        return Ok(());
    };
    if !track && !remote_tracking {
        return Ok(());
    }
    branch::set_upstream_safe_with_output(new_branch, spec, output)
        .await
        .map_err(CheckoutError::DelegatedCli)
}

/// Whether `spec` names an existing remote-tracking branch: a
/// `refs/remotes/...` / `<remote>/<branch>` shape, or a bare configured remote
/// whose cached HEAD exists.
async fn start_point_is_remote_tracking(spec: &str) -> Result<bool, CheckoutError> {
    let short = spec.strip_prefix("refs/remotes/").unwrap_or(spec);
    if let Some((remote, branch)) = short.split_once('/') {
        if branch.is_empty() {
            return Ok(false);
        }
        let full = format!("refs/remotes/{remote}/{branch}");
        if Branch::find_branch_result(&full, Some(remote))
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?
            .is_some()
        {
            return Ok(true);
        }
        return Branch::find_branch_result(branch, Some(remote))
            .await
            .map_err(|error| map_checkout_branch_store_error("resolve branch", error))
            .map(|branch| branch.is_some());
    }
    if short.is_empty() {
        return Ok(false);
    }
    Head::remote_current_result(short)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve remote HEAD", error))
        .map(|head| head.is_some())
}

async fn resolve_checkout_create_startpoint(
    start_point: Option<&str>,
) -> Result<ObjectHash, CheckoutError> {
    let commit_id = match start_point {
        Some(spec) => get_commit_base(spec)
            .await
            .ok()
            .or_else(|| crate::internal::object_format::parse_repo_oid(spec).ok())
            .ok_or_else(|| CheckoutError::InvalidObjectName(spec.to_string()))?,
        None => match Head::current_commit_result().await.map_err(|error| {
            CheckoutError::BranchStoreCorrupt {
                context: "resolve HEAD commit".to_string(),
                detail: error.to_string(),
            }
        })? {
            Some(commit_id) => commit_id,
            None => {
                let current = match Head::current().await {
                    Head::Branch(name) => name,
                    Head::Detached(commit_hash) => commit_hash.to_string(),
                };
                return Err(CheckoutError::InvalidObjectName(current));
            }
        },
    };
    let display = start_point
        .map(str::to_string)
        .unwrap_or_else(|| commit_id.to_string());
    load_object::<Commit>(&commit_id).map_err(|_| CheckoutError::InvalidObjectName(display))?;
    Ok(commit_id)
}

async fn reset_and_switch_branch(
    branch_name: &str,
    target_commit: ObjectHash,
    output: &OutputConfig,
) -> Result<ObjectHash, CheckoutError> {
    if !branch::is_valid_git_branch_name(branch_name) {
        return Err(CheckoutError::DelegatedCli(
            CliError::fatal(format!("'{branch_name}' is not a valid branch name"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        ));
    }
    if is_ai_managed_branch(branch_name) {
        return Err(CheckoutError::CreatingBranchBlocked(
            branch_name.to_string(),
        ));
    }
    Branch::update_branch(branch_name, &target_commit.to_string(), None)
        .await
        .map_err(|error| CheckoutError::BranchCreate {
            branch: branch_name.to_string(),
            detail: error.to_string(),
        })?;
    switch_branch_with_output(branch_name, output, true).await
}

async fn get_remote(branch_name: &str, output: &OutputConfig) -> Result<ObjectHash, CheckoutError> {
    let remote_branch_name: String = format!("origin/{branch_name}");
    let child_output = silent_child_output(output);

    create_and_switch_new_branch(branch_name, None, false, &child_output)
        .await
        .map_err(|err| wrap_remote_proxy_error("create local tracking branch", err))?;
    // Set branch upstream
    branch::set_upstream_safe_with_output(branch_name, &remote_branch_name, &child_output)
        .await
        .map_err(|err| CheckoutError::RemoteSyncFailed {
            stage: "set upstream",
            source: Box::new(err),
        })?;
    // Synchronous branches
    // Use the pull command to update the local branch with the latest changes from the remote branch
    pull::execute_safe(pull::PullArgs::make(None, None), &child_output)
        .await
        .map_err(|err| CheckoutError::RemoteSyncFailed {
            stage: "pull from remote",
            source: Box::new(err),
        })?;
    Head::current_commit_result()
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve checkout result", error))?
        .ok_or(CheckoutError::RemoteHeadMissing)
}

/// Converts a [`CheckoutError`] surfaced by the local-creation step of remote tracking
/// into a [`CheckoutError::RemoteSyncFailed`] envelope so downstream callers see a single
/// proxy-error variant regardless of which sub-step failed.
fn wrap_remote_proxy_error(stage: &'static str, err: CheckoutError) -> CheckoutError {
    match err {
        already @ CheckoutError::RemoteSyncFailed { .. } => already,
        other => CheckoutError::RemoteSyncFailed {
            stage,
            source: Box::new(CliError::from(other)),
        },
    }
}

/// Returns `Ok(Some(true))` if remote branch found, `Ok(Some(false))` if local branch found,
/// `Ok(None)` if already on the branch.
pub async fn check_branch(branch_name: &str) -> CliResult<Option<bool>> {
    check_branch_with_output(branch_name, &OutputConfig::default())
        .await
        .map_err(CliError::from)
}

async fn check_branch_with_output(
    branch_name: &str,
    output: &OutputConfig,
) -> Result<Option<bool>, CheckoutError> {
    if current_branch_result().await? == Some(branch_name.to_string()) {
        info_println!(output, "Already on {branch_name}");
        return Ok(None);
    }

    let target_branch: Option<Branch> = Branch::find_branch_result(branch_name, None)
        .await
        .map_err(|error| map_checkout_branch_store_error("resolve branch", error))?;
    if target_branch.is_none() {
        let remote_branch_name: String = format!("origin/{branch_name}");
        if !Branch::search_branch_result(&remote_branch_name)
            .await
            .map_err(|error| {
                map_checkout_branch_store_error("search remote tracking branches", error)
            })?
            .is_empty()
        {
            info_println!(
                output,
                "branch '{branch_name}' set up to track '{remote_branch_name}'."
            );
            Ok(Some(true))
        } else {
            Err(CheckoutError::PathSpecNotMatched(branch_name.to_string()))
        }
    } else {
        info_println!(output, "Switched to branch '{branch_name}'");
        Ok(Some(false))
    }
}

async fn check_and_switch_branch(
    branch_name: &str,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    output: &OutputConfig,
    ignore_other: bool,
) -> Result<CheckoutOutput, CheckoutError> {
    let child_output = silent_child_output(output);
    match check_branch_with_output(branch_name, &child_output).await? {
        Some(true) => {
            let commit = get_remote(branch_name, output).await?.to_string();
            Ok(CheckoutOutput {
                action: "track".to_string(),
                previous_branch,
                previous_commit,
                branch: Some(branch_name.to_string()),
                commit: Some(commit.clone()),
                short_commit: Some(short_oid(&commit)),
                switched: true,
                created: true,
                pulled: true,
                already_on: false,
                detached: false,
                tracking: Some(CheckoutTrackingOutput {
                    remote: "origin".to_string(),
                    remote_branch: format!("origin/{branch_name}"),
                }),
                restore: None,
            })
        }
        Some(false) => {
            let commit = switch_branch_with_output(branch_name, &child_output, ignore_other)
                .await?
                .to_string();
            Ok(CheckoutOutput {
                action: "switch".to_string(),
                previous_branch,
                previous_commit,
                branch: Some(branch_name.to_string()),
                commit: Some(commit.clone()),
                short_commit: Some(short_oid(&commit)),
                switched: true,
                created: false,
                pulled: false,
                already_on: false,
                detached: false,
                tracking: None,
                restore: None,
            })
        }
        None => Ok(CheckoutOutput {
            action: "already-on".to_string(),
            previous_branch: previous_branch.clone(),
            previous_commit: previous_commit.clone(),
            branch: Some(branch_name.to_string()),
            commit: previous_commit.clone(),
            short_commit: previous_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: true,
            detached: false,
            tracking: None,
            restore: None,
        }),
    }
}

async fn checkout_detached(
    _target: String,
    commit_id: ObjectHash,
    previous_branch: Option<String>,
    previous_commit: Option<String>,
    output: &OutputConfig,
) -> Result<CheckoutOutput, CheckoutError> {
    switch::checkout_to_commit(commit_id, output)
        .await
        .map_err(map_switch_error)?;

    Ok(CheckoutOutput {
        action: "detach".to_string(),
        previous_branch,
        previous_commit,
        branch: None,
        commit: Some(commit_id.to_string()),
        short_commit: Some(short_oid(&commit_id.to_string())),
        switched: true,
        created: false,
        pulled: false,
        already_on: false,
        detached: true,
        tracking: None,
        restore: None,
    })
}

async fn show_current_branch(
    current_branch: Option<String>,
    current_commit: Option<String>,
) -> Result<CheckoutOutput, CheckoutError> {
    match current_branch {
        None => {
            let commit =
                current_commit
                    .clone()
                    .ok_or_else(|| CheckoutError::BranchStoreCorrupt {
                        context: "resolve detached HEAD".to_string(),
                        detail: "HEAD does not point to a commit".to_string(),
                    })?;
            Ok(CheckoutOutput {
                action: "show-current".to_string(),
                previous_branch: None,
                previous_commit: Some(commit.clone()),
                branch: None,
                commit: Some(commit.clone()),
                short_commit: Some(short_oid(&commit)),
                switched: false,
                created: false,
                pulled: false,
                already_on: false,
                detached: true,
                tracking: None,
                restore: None,
            })
        }
        Some(current_branch) => Ok(CheckoutOutput {
            action: "show-current".to_string(),
            previous_branch: Some(current_branch.clone()),
            previous_commit: current_commit.clone(),
            branch: Some(current_branch),
            commit: current_commit.clone(),
            short_commit: current_commit.as_deref().map(short_oid),
            switched: false,
            created: false,
            pulled: false,
            already_on: false,
            detached: false,
            tracking: None,
            restore: None,
        }),
    }
}

fn render_checkout_output(result: &CheckoutOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("checkout", result, output);
    }
    if output.quiet {
        return Ok(());
    }

    match result.action.as_str() {
        "show-current" if result.detached => {
            if let Some(short_commit) = &result.short_commit {
                println!("HEAD detached at {short_commit}");
            }
        }
        "show-current" => {
            if let Some(branch) = &result.branch {
                println!("Current branch is {branch}.");
            }
        }
        "already-on" => {
            if let Some(branch) = &result.branch {
                println!("Already on {branch}");
            }
        }
        "create" => {
            if let Some(branch) = &result.branch {
                println!("Switched to a new branch '{branch}'");
            }
        }
        "switch" => {
            if let Some(branch) = &result.branch {
                println!("Switched to branch '{branch}'");
            }
        }
        "track" => {
            if let (Some(branch), Some(tracking)) = (&result.branch, &result.tracking) {
                println!(
                    "branch '{branch}' set up to track '{}'.",
                    tracking.remote_branch
                );
                println!("Switched to a new branch '{branch}'");
            }
        }
        "restore-paths" => {
            if let Some(restore) = &result.restore {
                let total = restore.restored_files.len() + restore.deleted_files.len();
                if total > 0 {
                    let source_desc = restore.source.as_deref().unwrap_or("the index");
                    println!("Updated {total} path(s) from {source_desc}");
                }
            }
        }
        _ => {}
    }

    Ok(())
}

fn short_oid(oid: &str) -> String {
    oid.chars().take(8).collect()
}

fn silent_child_output(output: &OutputConfig) -> OutputConfig {
    let mut child = output.child_output_config();
    child.quiet = true;
    child
}

/// Unit tests for the checkout module
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_error_display_pins_owned_variants() {
        assert_eq!(
            CheckoutError::CheckingOutBranchBlocked("HEAD".to_string()).to_string(),
            "checking out 'HEAD' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::CreatingBranchBlocked("HEAD".to_string()).to_string(),
            "creating/switching to 'HEAD' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::SwitchingToBranchBlocked("intent".to_string()).to_string(),
            "switching to 'intent' branch is not allowed",
        );
        assert_eq!(
            CheckoutError::BranchNotFound("feature".to_string()).to_string(),
            "branch 'feature' not found",
        );
        assert_eq!(
            CheckoutError::PathSpecNotMatched("nonexistent".to_string()).to_string(),
            "path specification 'nonexistent' did not match any files known to libra",
        );
        assert_eq!(
            CheckoutError::DirtyUnstaged.to_string(),
            "unstaged changes, can't switch branch",
        );
        assert_eq!(
            CheckoutError::DirtyUncommitted.to_string(),
            "uncommitted changes, can't switch branch",
        );
        assert_eq!(
            CheckoutError::UntrackedOverwrite("src/new.rs".to_string()).to_string(),
            "untracked working tree file would be overwritten by checkout: src/new.rs",
        );
        assert_eq!(
            CheckoutError::BranchStoreRead {
                context: "load branch 'main'".to_string(),
                detail: "database is locked".to_string(),
            }
            .to_string(),
            "failed to load branch 'main': database is locked",
        );
        assert_eq!(
            CheckoutError::BranchStoreCorrupt {
                context: "resolve branch 'feature'".to_string(),
                detail: "ref points to non-commit object".to_string(),
            }
            .to_string(),
            "failed to resolve branch 'feature': ref points to non-commit object",
        );
        assert_eq!(
            CheckoutError::RemoteHeadMissing.to_string(),
            "checkout remote branch left HEAD without a commit",
        );
        assert_eq!(
            CheckoutError::UnbornHead.to_string(),
            "You are on a branch yet to be born",
        );
        let proxy_err = CliError::failure("remote not configured")
            .with_stable_code(StableErrorCode::NetworkUnavailable);
        assert_eq!(
            CheckoutError::RemoteSyncFailed {
                stage: "pull from remote",
                source: Box::new(proxy_err),
            }
            .to_string(),
            "failed to pull from remote during remote branch checkout: remote not configured",
        );
    }

    #[test]
    fn checkout_error_maps_owned_variants_to_stable_codes() {
        let cases: Vec<(CheckoutError, StableErrorCode)> = vec![
            (
                CheckoutError::CheckingOutBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::CreatingBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::SwitchingToBranchBlocked("intent".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::BranchNotFound("feature".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::PathSpecNotMatched("nope".to_string()),
                StableErrorCode::CliInvalidTarget,
            ),
            (
                CheckoutError::DirtyUnstaged,
                StableErrorCode::RepoStateInvalid,
            ),
            (
                CheckoutError::DirtyUncommitted,
                StableErrorCode::RepoStateInvalid,
            ),
            (
                CheckoutError::UntrackedOverwrite("a.txt".to_string()),
                StableErrorCode::ConflictOperationBlocked,
            ),
            (
                CheckoutError::BranchStoreRead {
                    context: "resolve branch".to_string(),
                    detail: "database is locked".to_string(),
                },
                StableErrorCode::IoReadFailed,
            ),
            (
                CheckoutError::BranchStoreCorrupt {
                    context: "resolve branch".to_string(),
                    detail: "ref points to non-commit object".to_string(),
                },
                StableErrorCode::RepoCorrupt,
            ),
            (
                CheckoutError::RemoteHeadMissing,
                StableErrorCode::RepoStateInvalid,
            ),
            (CheckoutError::UnbornHead, StableErrorCode::RepoStateInvalid),
        ];

        for (err, expected) in cases {
            let cli: CliError = err.into();
            assert_eq!(cli.stable_code(), expected);
        }
    }

    #[test]
    fn checkout_remote_sync_failed_preserves_inner_stable_code() {
        let inner = CliError::fatal("upstream missing")
            .with_stable_code(StableErrorCode::NetworkUnavailable);
        let wrapped = CheckoutError::RemoteSyncFailed {
            stage: "set upstream",
            source: Box::new(inner),
        };
        let cli: CliError = wrapped.into();
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkUnavailable);
        assert!(
            cli.message()
                .contains("failed to set upstream during remote branch checkout"),
            "got: {}",
            cli.message()
        );
        assert!(
            cli.message().contains("upstream missing"),
            "got: {}",
            cli.message()
        );
    }
}
