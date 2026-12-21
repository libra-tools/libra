//! Pull command combining fetch with merge or rebase depending on options, handling fast-forward checks and remote tracking setup.

use std::io::Write;

use clap::Parser;
use git_internal::errors::GitError;
use serde::Serialize;

use super::{fetch, merge, rebase, status};
use crate::{
    git_protocol::PKT_LINE_PROTOCOL_ERROR_PREFIX,
    internal::{
        config::{ConfigKv, LocalIdentityTarget, RemoteConfig, read_cascaded_config_value_strict},
        head::Head,
        protocol::repository_arg,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        ignore::IgnorePolicy,
        output::{OutputConfig, ProgressMode, emit_json_data},
    },
};

const PULL_EXAMPLES: &str = "\
EXAMPLES:
    libra pull                             Pull from tracking remote
    libra pull origin main                 Pull specific branch from origin
    libra pull --ff-only                   Refuse to create a merge commit
    libra pull --no-ff                     Always create a merge commit
    libra pull --rebase                    Rebase the current branch onto the upstream
    libra pull --commit                    Force a merge commit (override a prior --no-commit)
    libra pull --depth 1                   Shallow-fetch then integrate
    libra pull --autostash                 Stash a dirty tree, pull, then re-apply
    libra pull --notes                     Also fetch the file-dependency graph (local Libra source)
    libra pull --json                      Structured JSON output for agents
    libra pull --quiet                     Suppress progress output

NOTES:
    When no integration flags are given, pull uses configured defaults
    (`branch.<name>.rebase`, `pull.rebase`, and `pull.ff`) and falls back to
    the usual merge/fast-forward behavior. Use --ff-only to reject divergent
    histories instead of creating a merge commit, or --no-ff to force a merge
    commit even when a fast-forward is possible. Use --rebase to replay
    local-only commits onto the upstream tip instead, and --depth to limit the
    fetch to a shallow history before integrating.";

/// Fetch from a remote and integrate changes into the current branch.
// EXAMPLES are wired via `#[command(after_help = PULL_EXAMPLES)]` and render
// at the bottom of `libra pull --help`. The meta-commentary that used to live
// here as a `///` line leaked into clap's `--help` body.
#[derive(Parser, Debug)]
#[command(after_help = PULL_EXAMPLES)]
pub struct PullArgs {
    /// The repository to pull from
    repository: Option<String>,

    /// The refspecs to pull: one positive integration target and optional negative filters
    #[clap(requires("repository"))]
    refspec: Vec<String>,

    /// Rebase the current branch onto the upstream after fetching instead of merging
    #[clap(
        long,
        short = 'r',
        value_name = "MODE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        overrides_with_all = ["rebase", "no_rebase"]
    )]
    pub(crate) rebase: Option<String>,

    /// Merge instead of rebasing, countermanding an earlier
    /// `--rebase`/`-r` (last one on the command line wins), matching `git pull
    /// --no-rebase`. This overrides `pull.rebase` for the invocation.
    #[clap(long = "no-rebase", overrides_with_all = ["rebase", "no_rebase"])]
    no_rebase: bool,

    /// Be more verbose (combines with -q/--quiet in command-line order)
    #[clap(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,

    /// Populate the merge commit message with at most N one-line descriptions from merged commits
    #[clap(
        long = "log",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "20",
        allow_hyphen_values = true,
        overrides_with_all = ["log", "no_log"]
    )]
    log: Option<String>,

    /// Do not populate the merge commit message with one-line descriptions from merged commits
    #[clap(long = "no-log", overrides_with_all = ["log", "no_log"])]
    no_log: bool,

    /// Verify that the tip commit of the side branch being merged has a valid signature
    #[clap(
        long = "verify-signatures",
        overrides_with_all = ["verify_signatures", "no_verify_signatures"]
    )]
    verify_signatures: bool,

    /// Do not verify signatures on merged commits, overriding `merge.verifySignatures`
    #[clap(
        long = "no-verify-signatures",
        overrides_with_all = ["verify_signatures", "no_verify_signatures"]
    )]
    no_verify_signatures: bool,

    /// Refuse to merge unless the upstream can be fast-forwarded (last-one-wins with --ff/--no-ff; overrides --rebase)
    #[clap(long = "ff-only", overrides_with_all = ["ff", "no_ff", "ff_only"])]
    ff_only: bool,

    /// Allow a fast-forward merge, overriding `pull.ff` for the invocation (last-one-wins with --no-ff/--ff-only)
    #[clap(long, overrides_with_all = ["ff", "no_ff", "ff_only"])]
    ff: bool,

    /// Always create a merge commit even when fast-forward is possible (last-one-wins with --ff/--ff-only)
    #[clap(long = "no-ff", overrides_with_all = ["ff", "no_ff", "ff_only"])]
    no_ff: bool,

    /// Limit the fetch to the given number of commits from each tip (shallow fetch)
    #[clap(long)]
    depth: Option<usize>,

    /// Produce the merged tree but do not commit or move HEAD (ignored when rebasing diverged history)
    #[clap(long, conflicts_with_all = ["no_commit", "commit"])]
    squash: bool,

    /// Perform the merge but stop before committing, recording merge state
    #[clap(
        long = "no-commit",
        conflicts_with = "squash",
        overrides_with_all = ["commit", "no_commit"]
    )]
    no_commit: bool,

    /// Complete the merge by committing, overriding an earlier --no-commit (last one wins).
    #[clap(
        long,
        conflicts_with = "squash",
        overrides_with_all = ["commit", "no_commit"]
    )]
    commit: bool,

    /// Allow merging histories that have no common ancestor, matching Git's
    /// `pull --allow-unrelated-histories` (forwarded to the merge phase).
    #[clap(long = "allow-unrelated-histories")]
    allow_unrelated_histories: bool,

    /// Stash local (tracked) changes before integrating and re-apply them
    /// afterwards, so `pull` works on a dirty working tree.
    #[clap(long, overrides_with_all = ["autostash", "no_autostash"])]
    autostash: bool,

    /// Do not automatically stash local changes before pulling, overriding
    /// `pull.autostash`, `rebase.autostash`, and `merge.autostash`.
    #[clap(long = "no-autostash", overrides_with_all = ["autostash", "no_autostash"])]
    no_autostash: bool,

    /// Do not show the fetch progress meter, matching `git pull --no-progress`.
    #[clap(long = "no-progress")]
    no_progress: bool,

    /// Also fetch the file-dependency graph (`refs/notes/deps`, lore.md 3.2) from
    /// the upstream. Default OFF (Git never auto-fetches notes); v1 travels notes
    /// only from a local Libra source (see `_compatibility.md` D17). Forwarded to
    /// the underlying fetch.
    #[clap(long = "notes")]
    notes: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullRefUpdate {
    pub remote_ref: String,
    pub old_oid: Option<String>,
    pub new_oid: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullFetchResult {
    pub remote: String,
    pub url: String,
    pub refs_updated: Vec<PullRefUpdate>,
    pub objects_fetched: usize,
    /// Bytes received in the fetch pack stream (0 when nothing was transferred).
    pub bytes_received: usize,
    #[serde(skip)]
    display_remote: Option<String>,
    #[serde(skip)]
    direct_fetch_head_lines: Vec<String>,
    #[serde(skip)]
    ref_update_lines: Vec<String>,
    #[serde(skip)]
    verbose_up_to_date_lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullMergeResult {
    pub strategy: String,
    /// The previous HEAD commit before merge (None for root commits).
    pub old_commit: Option<String>,
    pub commit: Option<String>,
    pub files_changed: usize,
    pub up_to_date: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicted_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub aborted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub continued: bool,
    /// Autostash outcome from the merge-owned autostash (lore.md §1.8):
    /// `applied` / `stashed` / `kept`. Absent when off or clean (additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autostash: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullRebaseResult {
    /// One of `"fast-forwarded"`, `"already-up-to-date"`, `"completed"`, or `"no-commits"`.
    pub status: String,
    /// HEAD before the rebase.
    pub old_commit: String,
    /// HEAD after the rebase.
    pub commit: String,
    /// Number of commits replayed onto the upstream tip.
    pub replay_count: usize,
    /// True when the rebase did not move HEAD.
    pub up_to_date: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullOutput {
    pub branch: Option<String>,
    pub upstream: String,
    pub fetch: PullFetchResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<PullMergeResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebase: Option<PullRebaseResult>,
    #[serde(skip)]
    verbose: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PullError {
    #[allow(dead_code)]
    #[error("you are not currently on a branch")]
    NotOnBranch,

    #[error("you are not currently on a branch")]
    DetachedHeadNoTarget { rebase: bool },

    #[allow(dead_code)]
    #[error("pull --rebase is not supported on a detached HEAD")]
    DetachedHeadRebaseUnsupported,

    #[error("invalid value for '--rebase': '{0}'")]
    InvalidRebaseValue(String),

    #[allow(dead_code)]
    #[error("--rebase={value} (rebase-merges) is not supported by libra pull")]
    UnsupportedRebaseMode { value: String },

    #[error("option `log' expects an integer value with an optional k/m/g suffix")]
    InvalidLogValue,

    #[error("Updating an unborn branch with changes added to the index.")]
    UnbornRebaseWithIndex,

    #[error(
        "a merge is in progress in this worktree; conclude it first with \
         `libra merge --continue` or `libra merge --abort`"
    )]
    MergeInProgress,

    #[error("Pulling is not possible because you have unmerged files.")]
    UnmergedFiles,

    #[error(
        "You asked to pull from the remote '{remote}', but did not specify\n\
         a branch. Because this is not the default configured remote\n\
         for your current branch, you must specify a branch on the command line."
    )]
    ConfiguredRemoteNoBranch { remote: String },

    #[error("There are no candidates for merging among the refs that you just fetched.")]
    NoMergeCandidates,

    #[error("Your configuration specifies to merge with the ref '{merge_ref}'\nfrom the remote, but no such ref was fetched.")]
    ConfiguredRefNotFetched { merge_ref: String },

    #[error("unsupported pull refspec combination: expected at most one positive refspec and any number of negative filters")]
    UnsupportedRefspecCombination,

    #[error("Need to specify how to reconcile divergent branches.")]
    DivergentBranchesUnconfigured,

    #[error("cannot inspect this worktree's merge state: {0}")]
    LocalStateProbe(String),

    #[error("failed to inspect worktree status: {0}")]
    WorktreeStatus(String),

    #[error("cannot pull with rebase: You have unstaged changes.")]
    RebaseUnstagedChanges,

    #[error("cannot pull with rebase: Your index contains uncommitted changes.")]
    RebaseUncommittedChanges,

    #[error("there is no tracking information for the current branch")]
    NoTrackingInfo {
        branch: String,
        advice_remote: Option<String>,
        rebase: bool,
    },

    #[error("remote '{0}' not found")]
    RemoteNotFound(String),

    #[error(
        "cannot pull: branch '{branch}' tracks a local upstream; \
         network commands do not operate on local upstreams (issues/480 HP-16)"
    )]
    #[allow(dead_code)]
    LocalUpstream { branch: String },

    #[error("pull failed during fetch phase: {0}")]
    Fetch(#[source] fetch::FetchError),

    #[error("pull failed during merge phase: {0}")]
    Merge(#[source] merge::PullMergeError),

    #[error("pull failed during rebase phase: {0}")]
    Rebase(#[source] rebase::RebaseError),

    #[allow(dead_code)]
    #[error("pull --autostash failed: {0}")]
    Autostash(String),

    #[error("failed to read config '{key}': {detail}")]
    ConfigRead { key: String, detail: String },

    #[error("bad config value '{value}' for '{key}' (expected {expected})")]
    InvalidConfig {
        key: String,
        value: String,
        expected: &'static str,
    },

    #[allow(dead_code)]
    #[error("unsupported config value '{value}' for '{key}': {reason}")]
    UnsupportedConfig {
        key: String,
        value: String,
        reason: &'static str,
    },
}

impl From<PullError> for CliError {
    fn from(error: PullError) -> Self {
        match error {
            PullError::NotOnBranch => CliError::failure("you are not currently on a branch")
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("checkout a branch before pulling")
                .with_hint("use 'libra switch <branch>' to switch"),
            PullError::DetachedHeadNoTarget { rebase } => {
                CliError::unprefixed_failure(format_detached_head_advice(rebase))
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            PullError::DetachedHeadRebaseUnsupported => {
                CliError::failure("pull --rebase is not supported on a detached HEAD")
                    .with_stable_code(StableErrorCode::Unsupported)
                    .with_hint("check out a branch first, or pull without --rebase")
            }
            PullError::InvalidRebaseValue(value) => {
                CliError::command_usage(format!("invalid value for '--rebase': '{value}'"))
            }
            PullError::UnsupportedRebaseMode { value } => CliError::failure(format!(
                "--rebase={value} (rebase-merges) is not supported by libra pull"
            ))
            .with_stable_code(StableErrorCode::Unsupported)
            .with_hint("use --rebase for a linear replay, or --no-rebase to merge"),
            PullError::InvalidLogValue => CliError::command_usage(
                "option `log' expects an integer value with an optional k/m/g suffix",
            ),
            PullError::UnbornRebaseWithIndex => {
                CliError::fatal("Updating an unborn branch with changes added to the index.")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            }
            PullError::MergeInProgress => {
                CliError::failure("a merge is in progress in this worktree; conclude it first")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint("finish it with 'libra merge --continue'")
                    .with_hint("or discard it with 'libra merge --abort'")
            }
            PullError::UnmergedFiles => {
                CliError::failure("Pulling is not possible because you have unmerged files.")
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_exit_code(1)
                    .with_detail("phase", "merge")
                    .with_hint(
                        "Fix them up in the work tree, and then use 'libra add <file>' as appropriate to mark resolution and make a commit with 'libra commit'.",
                    )
            }
            PullError::ConfiguredRemoteNoBranch { remote } => CliError::unprefixed_failure(format!(
                "You asked to pull from the remote '{remote}', but did not specify\n\
                 a branch. Because this is not the default configured remote\n\
                 for your current branch, you must specify a branch on the command line."
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid),
            PullError::NoMergeCandidates => CliError::unprefixed_failure(
                "There are no candidates for merging among the refs that you just fetched.\n\
                 Generally this means that you provided a wildcard refspec which had no\n\
                 matches on the remote end.",
            )
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(1),
            PullError::ConfiguredRefNotFetched { merge_ref } => CliError::unprefixed_failure(
                format!(
                    "Your configuration specifies to merge with the ref '{merge_ref}'\n\
                     from the remote, but no such ref was fetched."
                ),
            )
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_exit_code(1),
            PullError::UnsupportedRefspecCombination => CliError::command_usage(
                "unsupported pull refspec combination: expected at most one positive refspec and any number of negative filters",
            ),
            PullError::DivergentBranchesUnconfigured => CliError::fatal(
                "Need to specify how to reconcile divergent branches.",
            )
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_hint(
                "You have divergent branches and need to specify how to reconcile them by running one of:\n\
                 \x20 libra config pull.rebase false  # merge\n\
                 \x20 libra config pull.rebase true   # rebase\n\
                 \x20 libra config pull.ff only       # fast-forward only",
            )
            .with_hint(
                "You can also pass --rebase, --no-rebase, or --ff-only on the command line to override the configured default per invocation.",
            ),
            PullError::LocalStateProbe(detail) => CliError::fatal(format!(
                "cannot inspect this worktree's merge state: {detail}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
            PullError::WorktreeStatus(detail) => {
                CliError::fatal(format!("failed to inspect worktree status: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
            PullError::RebaseUnstagedChanges => {
                CliError::failure("cannot pull with rebase: You have unstaged changes.")
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint("Please commit or stash them.")
            }
            PullError::RebaseUncommittedChanges => CliError::failure(
                "cannot pull with rebase: Your index contains uncommitted changes.",
            )
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("Please commit or stash them."),
            PullError::NoTrackingInfo {
                branch,
                advice_remote,
                rebase,
            } => CliError::unprefixed_failure(format_no_tracking_advice(
                &branch,
                advice_remote.as_deref(),
                rebase,
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid),
            PullError::RemoteNotFound(remote) => {
                CliError::command_usage(format!("remote '{remote}' not found"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra remote -v' to see configured remotes")
            }
            PullError::LocalUpstream { branch } => CliError::command_usage(format!(
                "cannot pull: branch '{branch}' tracks a local upstream; \
                 network commands do not operate on local upstreams (issues/480 HP-16)"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_detail("remote", ".")
            .with_detail("upstream_kind", "local")
            .with_hint("use 'libra branch --unset-upstream' to clear the local upstream")
            .with_hint("local-upstream network operations are tracked as issues/480 HP-16"),
            PullError::Fetch(error) => map_fetch_error_to_cli(&error).with_detail("phase", "fetch"),
            PullError::Merge(error) => map_merge_error_to_cli(&error).with_detail("phase", "merge"),
            PullError::Rebase(error) => CliError::from(error).with_detail("phase", "rebase"),
            PullError::Autostash(detail) => {
                CliError::failure(format!("pull --autostash failed: {detail}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_detail("phase", "autostash")
                    .with_hint(
                        "resolve the working tree, then recover the stash with 'libra stash pop'",
                    )
            }
            PullError::ConfigRead { key, detail } => {
                CliError::fatal(format!("failed to read config '{key}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_hint(format!(
                        "inspect or reset the value with 'libra config --get {key}'"
                    ))
            }
            PullError::InvalidConfig {
                key,
                value,
                expected,
            } => CliError::command_usage(format!(
                "bad config value '{value}' for '{key}' (expected {expected})"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(format!(
                "fix the offending value with 'libra config {key} <value>'"
            )),
            PullError::UnsupportedConfig { key, value, reason } => CliError::command_usage(
                format!("unsupported config value '{value}' for '{key}': {reason}"),
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(format!(
                "fix the offending value with 'libra config {key} <value>'"
            )),
        }
    }
}

impl PullArgs {
    pub fn make(repository: Option<String>, refspec: Option<String>) -> Self {
        Self {
            repository,
            refspec: refspec.into_iter().collect(),
            rebase: None,
            no_rebase: false,
            verbose: 0,
            log: None,
            no_log: false,
            verify_signatures: false,
            no_verify_signatures: false,
            ff_only: false,
            ff: false,
            no_ff: false,
            depth: None,
            squash: false,
            no_commit: false,
            commit: false,
            autostash: false,
            no_autostash: false,
            no_progress: false,
            notes: false,
            allow_unrelated_histories: false,
        }
    }
}

#[derive(Debug, Clone)]
enum PullFetchTarget {
    Branch {
        fetch_refspecs: Vec<String>,
        merge_target: String,
        rebase_target: String,
        suppress_tracking: bool,
        explicit_destination: bool,
    },
    NegativeOnly {
        fetch_refspecs: Vec<String>,
    },
    /// Configured remote without an explicit refspec (`DEFER-PL-07`): fetch
    /// using `remote.<name>.fetch`, then integrate `branch.<current>.merge`
    /// if the current branch tracks this remote, or fail with Git's guidance.
    ConfiguredRemoteDefault {
        remote_name: String,
        branch_name: String,
    },
    /// Anonymous repository without a refspec (ADR-PL-07 / PL-10): fetch the
    /// remote's advertised `HEAD` (symbolic or detached) without writing a
    /// remote-tracking ref and integrate its OID directly.
    RemoteHead,
}

#[derive(Debug, Clone)]
struct ResolvedPullTarget {
    branch: Option<String>,
    upstream: String,
    fetch_target: PullFetchTarget,
    remote_config: RemoteConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FastForwardPolicy {
    Allow,
    NoFf,
    Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebaseMode {
    False,
    True,
    Merges,
    Interactive,
}

impl RebaseMode {
    fn is_enabled(self) -> bool {
        !matches!(self, Self::False)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedRebaseValue {
    False,
    True,
    Merges,
    Interactive,
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebaseValueSource {
    Cli,
    Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EffectivePullOptions {
    /// Rebase intent resolved from CLI + config BEFORE `--ff-only` folding
    /// (ADR-PL-02). Drives pre-fetch rebase checks even when `--ff-only` folds
    /// dispatch to merge.
    requested_rebase: RebaseMode,
    /// Effective rebase mode after `--ff-only` folding.
    rebase_mode: RebaseMode,
    ff_only: bool,
    no_ff: bool,
    /// Whether any reconciliation strategy (`--rebase`, `--no-rebase`, `--ff`,
    /// `--no-ff`, `--ff-only`, `--squash`, `--no-commit`, `--commit`,
    /// `--allow-unrelated-histories`, `branch.<name>.rebase`, `pull.rebase`,
    /// `pull.ff`) was explicitly configured (`DEFER-PL-02`).
    reconciliation_configured: bool,
}

impl EffectivePullOptions {
    fn rebase(&self) -> bool {
        self.rebase_mode.is_enabled()
    }
}

pub async fn execute(args: PullArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Resolves the remote/upstream target for the current branch or CLI args.
/// - Fetches remote objects and updates remote-tracking refs.
/// - Fast-forwards the current branch and working tree when merge succeeds.
/// - Renders pull summary output.
///
/// # Errors
/// Returns [`CliError`] when the pull target cannot be resolved, fetch fails,
/// histories cannot be merged safely, or refs/worktree updates fail.
pub async fn execute_safe(args: PullArgs, output: &OutputConfig) -> CliResult<()> {
    // Part C W2 (§C.4.3/§C.4.4): every pull mode runs in any worktree —
    // the fetch phase writes only repository-scoped state, merge/rebase run
    // on worktree-scoped state, and the rebase-path `--autostash` wrap uses
    // the shared stash stack through the stack-lock + by-id CAS protocol.
    let result = run_pull(args, output).await.map_err(CliError::from)?;
    render_pull_output(&result, output)
}

pub(crate) async fn run_pull(
    args: PullArgs,
    output: &OutputConfig,
) -> Result<PullOutput, PullError> {
    // PL-08: validate CLI `--log=<n>` before fetch (U-type refusal).
    let cli_log = parse_cli_log_option(&args)?;
    let branch = current_branch_for_pull().await;
    let effective = resolve_effective_pull_options(&args, branch.as_deref()).await?;
    // W2 r8 #2: a persisted merge must refuse the pull BEFORE target resolution
    // or fetch — the control slot only excludes concurrent control actions, and
    // a fetch would move FETCH_HEAD and the remote refs for a pull that has
    // nowhere to integrate.
    if !effective.rebase() && merge::merge_in_progress().map_err(PullError::LocalStateProbe)? {
        return Err(PullError::MergeInProgress);
    }
    // `DEFER-PL-03` (TC-2124): refuse an unmerged index before target
    // resolution or fetch with Git's exact diagnostic.
    if merge::has_unmerged_index_entries().map_err(PullError::LocalStateProbe)? {
        return Err(PullError::UnmergedFiles);
    }
    let ResolvedPullTarget {
        branch: target_branch,
        upstream: mut target_upstream,
        fetch_target,
        remote_config,
    } = resolve_pull_target(&args, branch.clone(), effective.rebase()).await?;
    let pull_autostash_config = read_pull_autostash_config().await?;
    let effective_rebase_autostash = if args.autostash {
        true
    } else if args.no_autostash {
        false
    } else if let Some(val) = pull_autostash_config {
        val
    } else if effective.requested_rebase.is_enabled() {
        read_rebase_autostash_config().await?.unwrap_or(false)
    } else {
        false
    };
    let merge_autostash_override = if args.autostash {
        Some(true)
    } else if args.no_autostash {
        Some(false)
    } else {
        pull_autostash_config
    };
    // ADR-PL-02 / PL-05 / PL-15 (`builtin/pull.c:1079-1089`): when rebase was
    // requested (before `--ff-only` folding), run pre-fetch rebase checks so no
    // objects or remote-tracking refs are written on refusal.
    if effective.requested_rebase.is_enabled() {
        if Head::current_commit().await.is_none() {
            // PL-05: unborn branch with staged index entries must fail before fetch.
            ensure_empty_index_for_unborn_pull_rebase()?;
        } else if !effective_rebase_autostash {
            // PL-15 / DEFER-PL-12: born branch without effective autostash refuses tracked local changes.
            ensure_clean_worktree_for_pull_rebase().await?;
        }
    }
    // `--no-progress` forwards to the fetch: suppress its "Receiving objects"
    // meter just like `git pull --no-progress`.
    let child_output = child_output_for_pull(output);
    let child_output =
        fetch::apply_no_progress(&child_output, args.no_progress).unwrap_or(child_output);
    let verbose = args.verbose > 0;

    let (fetch_result, merge_target, rebase_target) = match fetch_target {
        PullFetchTarget::Branch {
            fetch_refspecs,
            merge_target,
            rebase_target,
            suppress_tracking,
            explicit_destination,
        } => {
            let (fetch_result, untracked_oid) = fetch::fetch_refspec_for_pull(
                remote_config,
                fetch_refspecs,
                suppress_tracking,
                target_branch.as_deref(),
                args.depth,
                args.notes,
                &child_output,
            )
            .await
            .map_err(PullError::Fetch)?;
            if !fetch_result.has_merge_candidates() {
                report_pull_fetch_before_integration_error(
                    fetch_result,
                    output,
                    verbose,
                    args.repository.is_some(),
                )?;
                return Err(PullError::NoMergeCandidates);
            }
            let (merge_target, rebase_target) = if let Some(direct_oid) = untracked_oid {
                (direct_oid.clone(), direct_oid)
            } else if explicit_destination
                && let Some(written_dest) = fetch_result.first_tracked_destination()
            {
                (written_dest.to_string(), written_dest.to_string())
            } else {
                (merge_target, rebase_target)
            };
            (fetch_result, merge_target, rebase_target)
        }
        PullFetchTarget::NegativeOnly { fetch_refspecs } => {
            let (fetch_result, _) = fetch::fetch_refspec_for_pull(
                remote_config,
                fetch_refspecs,
                false,
                target_branch.as_deref(),
                args.depth,
                args.notes,
                &child_output,
            )
            .await
            .map_err(PullError::Fetch)?;
            report_pull_fetch_before_integration_error(fetch_result, output, verbose, true)?;
            return Err(PullError::NoMergeCandidates);
        }
        PullFetchTarget::ConfiguredRemoteDefault {
            remote_name,
            branch_name,
        } => {
            let fetch_result = fetch::fetch_remote_default_for_pull(
                remote_config,
                args.depth,
                args.notes,
                &child_output,
            )
            .await
            .map_err(PullError::Fetch)?;
            let branch_cfg = ConfigKv::branch_config(&branch_name).await.ok().flatten();
            let Some(branch_cfg) = branch_cfg.filter(|cfg| cfg.remote == remote_name) else {
                report_pull_fetch_before_integration_error(fetch_result, output, verbose, false)?;
                return Err(PullError::ConfiguredRemoteNoBranch {
                    remote: remote_name,
                });
            };
            let full_merge_ref = if branch_cfg.merge.starts_with("refs/") {
                branch_cfg.merge.clone()
            } else {
                format!("refs/heads/{}", branch_cfg.merge)
            };
            let short_branch = full_merge_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&full_merge_ref)
                .to_string();
            let Some(tracking_ref) = fetch_result.resolved_tracking_target(&full_merge_ref) else {
                report_pull_fetch_before_integration_error(fetch_result, output, verbose, false)?;
                return Err(PullError::ConfiguredRefNotFetched {
                    merge_ref: full_merge_ref,
                });
            };
            fetch::write_fetch_head_for_single_remote(&fetch_result).map_err(PullError::Fetch)?;
            fetch_result.release_pack_pin();
            let upstream = format!("{remote_name}/{short_branch}");
            target_upstream = upstream.clone();
            let fetch_summary = build_pull_fetch_result(fetch_result, false);
            return run_pull_integrate(
                args,
                output,
                effective,
                target_branch,
                target_upstream,
                fetch_summary,
                tracking_ref,
                upstream,
                cli_log,
                effective_rebase_autostash,
                merge_autostash_override,
                verbose,
            )
            .await;
        }
        PullFetchTarget::RemoteHead => {
            let (fetch_result, head_oid) = fetch::fetch_remote_head_for_pull(
                remote_config,
                args.depth,
                args.notes,
                &child_output,
            )
            .await
            .map_err(PullError::Fetch)?;
            (fetch_result, head_oid.clone(), head_oid)
        }
    };
    fetch::write_fetch_head_for_single_remote(&fetch_result).map_err(PullError::Fetch)?;
    // FETCH_HEAD and ref updates have landed — release the pack's `.keep` pin now.
    fetch_result.release_pack_pin();

    let show_direct_fetch_head = args.repository.is_some();
    let fetch_summary = build_pull_fetch_result(fetch_result, show_direct_fetch_head);
    run_pull_integrate(
        args,
        output,
        effective,
        target_branch,
        target_upstream,
        fetch_summary,
        merge_target,
        rebase_target,
        cli_log,
        effective_rebase_autostash,
        merge_autostash_override,
        verbose,
    )
    .await
}

fn build_pull_fetch_result(
    fetch_result: fetch::FetchRepositoryResult,
    show_direct_fetch_head: bool,
) -> PullFetchResult {
    let display_remote = Some(fetch_result.display_remote_name().to_string());
    let direct_fetch_head_lines = if show_direct_fetch_head {
        fetch_result.direct_fetch_head_lines()
    } else {
        Vec::new()
    };
    let ref_update_lines = fetch_result.ref_update_lines();
    let verbose_up_to_date_lines = fetch_result.verbose_up_to_date_lines();
    PullFetchResult {
        remote: fetch_result.remote,
        url: fetch_result.url,
        refs_updated: fetch_result
            .refs_updated
            .into_iter()
            .map(|update| PullRefUpdate {
                remote_ref: update.remote_ref,
                old_oid: update.old_oid,
                new_oid: update.new_oid,
            })
            .collect(),
        objects_fetched: fetch_result.objects_fetched,
        bytes_received: fetch_result.bytes_received,
        display_remote,
        direct_fetch_head_lines,
        ref_update_lines,
        verbose_up_to_date_lines,
    }
}

/// Persist and report the completed fetch before returning an integration
/// error. In particular, an empty negative-filtered selection with default tag
/// handling replaces `FETCH_HEAD` with an empty file, but must never fall back
/// to a stale tracking ref or the advertised remote HEAD.
fn report_pull_fetch_before_integration_error(
    fetch_result: fetch::FetchRepositoryResult,
    output: &OutputConfig,
    verbose: bool,
    show_direct_fetch_head: bool,
) -> Result<(), PullError> {
    fetch::write_fetch_head_for_single_remote(&fetch_result).map_err(PullError::Fetch)?;
    fetch_result.release_pack_pin();
    let fetch_summary = build_pull_fetch_result(fetch_result, show_direct_fetch_head);
    if !output.is_json() && !output.quiet {
        let stderr = std::io::stderr();
        let mut err_writer = stderr.lock();
        let _ = emit_pull_fetch_report(&mut err_writer, &fetch_summary, verbose);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_pull_integrate(
    args: PullArgs,
    output: &OutputConfig,
    effective: EffectivePullOptions,
    target_branch: Option<String>,
    target_upstream: String,
    fetch_summary: PullFetchResult,
    merge_target: String,
    rebase_target: String,
    cli_log: Option<usize>,
    effective_rebase_autostash: bool,
    merge_autostash_override: Option<bool>,
    verbose: bool,
) -> Result<PullOutput, PullError> {
    let child_output = child_output_for_pull(output);
    let child_output =
        fetch::apply_no_progress(&child_output, args.no_progress).unwrap_or(child_output);

    // ADR-PL-02 / PL-05 / PL-15 (`builtin/pull.c:1172-1176`): when effective
    // mode is rebase and HEAD is unborn (`pull_into_void`) or an ancestor of
    // the fetched tip (fast-forwardable or already up to date), dispatch
    // through fast-forward merge instead of rebase (forwarding
    // `--squash`/`--no-commit`/`--commit`/`--verify-signatures`/`--autostash`).
    // Diverged and local-ahead histories continue to rebase.
    let dispatch_rebase = if effective.rebase() {
        !rebase_can_fast_forward_or_unborn(&merge_target).await?
    } else {
        false
    };

    // `DEFER-PL-02`: when histories have diverged and the user specified no
    // reconciliation policy via CLI or `pull.rebase`/`branch.<name>.rebase`/`pull.ff`,
    // refuse with Git's exit-128 reconciliation guidance after reporting the fetch.
    if !dispatch_rebase
        && !effective.reconciliation_configured
        && histories_are_divergent(&merge_target).await?
    {
        if !output.is_json() && !output.quiet {
            let stderr = std::io::stderr();
            let mut err_writer = stderr.lock();
            let _ = emit_pull_fetch_report(&mut err_writer, &fetch_summary, verbose);
        }
        return Err(PullError::DivergentBranchesUnconfigured);
    }

    if dispatch_rebase {
        // ADR-PL-09 / PL-09 (`builtin/pull.c:778-779`): warn only when truly
        // running rebase and CLI `--verify-signatures` was given.
        if args.verify_signatures {
            crate::utils::error::emit_warning("ignoring --verify-signatures for rebase");
        }
        rebase::preflight_gitlinks_for_pull(&rebase_target)
            .await
            .map_err(PullError::Rebase)?;
    }

    if dispatch_rebase {
        let rebase_result = match effective.rebase_mode {
            RebaseMode::Interactive => {
                rebase::run_interactive_rebase_for_pull(
                    &rebase_target,
                    effective_rebase_autostash,
                    &child_output,
                )
                .await
            }
            RebaseMode::Merges => {
                rebase::run_merges_rebase_for_pull(
                    &rebase_target,
                    effective_rebase_autostash,
                    &child_output,
                )
                .await
            }
            RebaseMode::True | RebaseMode::False => {
                rebase::run_rebase_for_pull(
                    &rebase_target,
                    effective_rebase_autostash,
                    &child_output,
                )
                .await
            }
        };
        match rebase_result {
            Ok(rebase_summary) => {
                let up_to_date = matches!(
                    rebase_summary.status.as_str(),
                    "already-up-to-date" | "no-commits"
                ) || rebase_summary.old_commit == rebase_summary.commit;
                Ok(PullOutput {
                    branch: target_branch,
                    upstream: target_upstream,
                    fetch: fetch_summary,
                    merge: None,
                    rebase: Some(PullRebaseResult {
                        status: rebase_summary.status,
                        old_commit: rebase_summary.old_commit,
                        commit: rebase_summary.commit,
                        replay_count: rebase_summary.replay_count,
                        up_to_date,
                    }),
                    verbose,
                })
            }
            Err(error) => Err(PullError::Rebase(error)),
        }
    } else {
        // GC-PL-05 C-type / PL-08 / PL-09 / TC-2138: read `merge.log` and
        // `pull.verifySignatures` -> `merge.verifySignatures` on every merge
        // dispatch (including fast-forwardable rebase), even when CLI override
        // flags are given, matching Git.
        let configured_merge_log = read_pull_merge_log_config().await?;
        let configured_verify_signatures = read_pull_merge_verify_signatures_config().await?;
        let effective_merge_log = if args.no_log {
            0
        } else if let Some(cli_n) = cli_log {
            cli_n
        } else {
            configured_merge_log
        };
        let effective_verify_signatures = if args.verify_signatures {
            true
        } else if args.no_verify_signatures {
            false
        } else {
            configured_verify_signatures.unwrap_or(false)
        };
        let ff_only = effective.ff_only || effective.rebase();
        let no_ff = if effective.rebase() {
            false
        } else {
            effective.no_ff
        };
        match merge::run_merge_for_pull_with_options(
            &merge_target,
            &target_upstream,
            &child_output,
            merge::PullMergeOptions {
                ff_only,
                no_ff,
                // `pull` does not expose merge strategies, strategy options,
                // or whitespace controls; unrelated-history override is exposed.
                strategy: None,
                favor: None,
                whitespace: None,
                renormalize: None,
                allow_unrelated_histories: args.allow_unrelated_histories,
                message: None,
                into_name: None,
                cleanup: None,
                edit: false,
                squash: args.squash,
                no_commit: args.no_commit,
                skip_hooks: false,
                verify_signatures: effective_verify_signatures,
                merge_log: effective_merge_log,
                // `pull` does not expose `--dry-run`.
                dry_run: false,
                // `pull` has no `--signoff` surface.
                signoff: false,
                show_stat: None,
                // `pull` has no rerere per-invocation override; inherit config.
                rerere_autoupdate: None,
                // `pull` exposes no merge-commit signing controls. Keep its
                // established unsigned merge behavior rather than inheriting
                // the public `merge` command's new signing default.
                signing_policy: Some(crate::command::history_config::CommitSigningPolicy::Disable),
                // `pull --autostash` / `--no-autostash` / `pull.autostash` on
                // the merge path ride the Git-faithful merge-owned autostash;
                // when unset, `merge.autostash` config is resolved inside merge.
                autostash: merge_autostash_override,
                preserve_held_autostash: false,
                strategy_evaluation: None,
                from_pull: true,
            },
        )
        .await
        {
            Ok(merge_result) => Ok(PullOutput {
                branch: target_branch,
                upstream: target_upstream,
                fetch: fetch_summary,
                merge: Some(PullMergeResult {
                    strategy: merge_result.strategy,
                    old_commit: merge_result.old_commit,
                    commit: merge_result.commit,
                    files_changed: merge_result.files_changed,
                    up_to_date: merge_result.up_to_date,
                    parents: merge_result.parents,
                    conflicted_paths: merge_result.conflicted_paths,
                    aborted: merge_result.aborted,
                    continued: merge_result.continued,
                    autostash: merge_result.autostash,
                }),
                rebase: None,
                verbose,
            }),
            Err(error) => Err(PullError::Merge(error)),
        }
    }
}

async fn current_branch_for_pull() -> Option<String> {
    match Head::current().await {
        Head::Branch(name) => Some(name),
        Head::Detached(_) => None,
    }
}

fn ensure_empty_index_for_unborn_pull_rebase() -> Result<(), PullError> {
    let index_path = crate::utils::path::index();
    if !index_path.exists() {
        return Ok(());
    }
    let index = git_internal::internal::index::Index::load(&index_path)
        .map_err(|error| PullError::WorktreeStatus(format!("failed to load index: {error}")))?;
    if index.tracked_entries(0).is_empty()
        && index.tracked_entries(1).is_empty()
        && index.tracked_entries(2).is_empty()
        && index.tracked_entries(3).is_empty()
    {
        Ok(())
    } else {
        Err(PullError::UnbornRebaseWithIndex)
    }
}

async fn ensure_clean_worktree_for_pull_rebase() -> Result<(), PullError> {
    let unstaged = status::changes_to_be_staged_with_policy(IgnorePolicy::Respect)
        .map_err(|error| PullError::WorktreeStatus(error.to_string()))?;
    if !unstaged.modified.is_empty() || !unstaged.deleted.is_empty() || !unstaged.renamed.is_empty()
    {
        return Err(PullError::RebaseUnstagedChanges);
    }

    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| PullError::WorktreeStatus(error.to_string()))?;
    if !staged.new.is_empty()
        || !staged.modified.is_empty()
        || !staged.deleted.is_empty()
        || !staged.renamed.is_empty()
    {
        return Err(PullError::RebaseUncommittedChanges);
    }

    Ok(())
}

async fn histories_are_divergent(merge_target: &str) -> Result<bool, PullError> {
    let Some(head_id) = Head::current_commit().await else {
        return Ok(false);
    };
    let Ok(target_id) = crate::utils::util::get_commit_base(merge_target).await else {
        return Ok(false);
    };
    if head_id == target_id {
        return Ok(false);
    }
    let head_is_ancestor =
        crate::internal::merge_base::is_ancestor(&head_id, &target_id).map_err(|error| {
            PullError::WorktreeStatus(format!(
                "failed to check ancestry between HEAD and '{merge_target}': {error}"
            ))
        })?;
    if head_is_ancestor {
        return Ok(false);
    }
    let target_is_ancestor = crate::internal::merge_base::is_ancestor(&target_id, &head_id)
        .map_err(|error| {
            PullError::WorktreeStatus(format!(
                "failed to check ancestry between '{merge_target}' and HEAD: {error}"
            ))
        })?;
    if target_is_ancestor {
        return Ok(false);
    }
    // Only consider histories divergent (requiring reconciliation policy) when
    // they share a common ancestor; unrelated histories keep hitting merge's
    // explicit `refusing to merge unrelated histories` refusal.
    let base = crate::internal::merge_base::merge_base(&head_id, &target_id).map_err(|error| {
        PullError::WorktreeStatus(format!(
            "failed to compute merge base between HEAD and '{merge_target}': {error}"
        ))
    })?;
    Ok(base.is_some())
}

async fn read_pull_autostash_config() -> Result<Option<bool>, PullError> {
    read_pull_bool_config("pull.autostash").await
}

async fn read_rebase_autostash_config() -> Result<Option<bool>, PullError> {
    read_pull_bool_config("rebase.autostash").await
}

async fn read_pull_bool_config(key: &str) -> Result<Option<bool>, PullError> {
    let Some(value) = read_pull_config(key).await? else {
        return Ok(None);
    };
    let parsed = crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
        PullError::InvalidConfig {
            key: key.to_string(),
            value,
            expected: "a Git boolean",
        }
    })?;
    Ok(Some(parsed))
}

async fn rebase_can_fast_forward_or_unborn(merge_target: &str) -> Result<bool, PullError> {
    let Some(head_id) = Head::current_commit().await else {
        // PL-05: unborn branch uses the initial fast-forward merge path (`pull_into_void`).
        return Ok(true);
    };
    let Ok(target_id) = crate::utils::util::get_commit_base(merge_target).await else {
        return Ok(false);
    };
    crate::internal::merge_base::is_ancestor(&head_id, &target_id).map_err(|error| {
        PullError::WorktreeStatus(format!(
            "failed to check ancestry between HEAD and '{merge_target}': {error}"
        ))
    })
}

fn parse_cli_log_option(args: &PullArgs) -> Result<Option<usize>, PullError> {
    if args.no_log {
        return Ok(None);
    }
    let Some(raw) = args.log.as_deref() else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    let Some(parsed) = crate::internal::config::parse_git_config_int(&normalized) else {
        return Err(PullError::InvalidLogValue);
    };
    if parsed <= 0 {
        Ok(Some(0))
    } else {
        usize::try_from(parsed)
            .map(Some)
            .map_err(|_| PullError::InvalidLogValue)
    }
}

#[cfg(debug_assertions)]
fn injected_pull_config_read_failure(
    key: &str,
) -> Option<crate::command::history_config::HistoryConfigError> {
    if std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).as_deref()
        == Some(std::ffi::OsStr::new("1"))
        && std::env::var("LIBRA_TEST_PULL_FAIL_CONFIG_READ")
            .ok()
            .as_deref()
            == Some(key)
    {
        return Some(crate::command::history_config::HistoryConfigError::Read {
            key: key.to_string(),
            detail: "injected failpoint".to_string(),
        });
    }
    None
}

#[cfg(not(debug_assertions))]
fn injected_pull_config_read_failure(
    _key: &str,
) -> Option<crate::command::history_config::HistoryConfigError> {
    None
}

async fn read_pull_merge_log_config() -> Result<usize, PullError> {
    if let Some(err) = injected_pull_config_read_failure("merge.log") {
        return Err(PullError::Merge(merge::PullMergeError::HistoryConfig(err)));
    }
    crate::command::history_config::merge_log_limit()
        .await
        .map_err(|err| PullError::Merge(merge::PullMergeError::HistoryConfig(err)))
}

async fn read_pull_merge_verify_signatures_config() -> Result<Option<bool>, PullError> {
    if let Some(err) = injected_pull_config_read_failure("pull.verifySignatures") {
        return Err(PullError::Merge(merge::PullMergeError::HistoryConfig(err)));
    }
    match read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "pull.verifySignatures",
    )
    .await
    {
        Ok(Some(raw)) => {
            let parsed = crate::internal::config::parse_git_config_bool(&raw).ok_or_else(|| {
                PullError::Merge(merge::PullMergeError::HistoryConfig(
                    crate::command::history_config::HistoryConfigError::Invalid {
                        key: "pull.verifySignatures".to_string(),
                        value: raw,
                        expected: "a Git boolean",
                    },
                ))
            })?;
            return Ok(Some(parsed));
        }
        Ok(None) => {}
        Err(error) => {
            return Err(PullError::Merge(merge::PullMergeError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Read {
                    key: "pull.verifySignatures".to_string(),
                    detail: format!("{error:#}"),
                },
            )));
        }
    }
    if let Some(err) = injected_pull_config_read_failure("merge.verifySignatures") {
        return Err(PullError::Merge(merge::PullMergeError::HistoryConfig(err)));
    }
    crate::command::history_config::merge_verify_signatures()
        .await
        .map_err(|err| PullError::Merge(merge::PullMergeError::HistoryConfig(err)))
}

#[cfg(test)]
pub(crate) async fn resolved_pull_mode(args: &PullArgs) -> Option<bool> {
    let branch = current_branch_for_pull().await;
    let effective = resolve_effective_pull_options(args, branch.as_deref())
        .await
        .ok()?;
    Some(effective.rebase())
}

fn parse_rebase_value(value: &str, source: RebaseValueSource) -> ParsedRebaseValue {
    if source == RebaseValueSource::Cli && value.is_empty() {
        return ParsedRebaseValue::False;
    }
    if let Some(enabled) = crate::internal::config::parse_git_config_bool(value) {
        return if enabled {
            ParsedRebaseValue::True
        } else {
            ParsedRebaseValue::False
        };
    }
    let token = match source {
        RebaseValueSource::Cli => value,
        RebaseValueSource::Config => value.trim(),
    };
    match token {
        "merges" | "m" => ParsedRebaseValue::Merges,
        "interactive" | "i" => ParsedRebaseValue::Interactive,
        _ => ParsedRebaseValue::Invalid,
    }
}

fn resolve_cli_rebase(args: &PullArgs) -> Result<Option<RebaseMode>, PullError> {
    if args.no_rebase {
        return Ok(Some(RebaseMode::False));
    }
    let Some(raw) = args.rebase.as_deref() else {
        return Ok(None);
    };
    match parse_rebase_value(raw, RebaseValueSource::Cli) {
        ParsedRebaseValue::False => Ok(Some(RebaseMode::False)),
        ParsedRebaseValue::True => Ok(Some(RebaseMode::True)),
        ParsedRebaseValue::Merges => Ok(Some(RebaseMode::Merges)),
        ParsedRebaseValue::Interactive => Ok(Some(RebaseMode::Interactive)),
        ParsedRebaseValue::Invalid => Err(PullError::InvalidRebaseValue(raw.to_string())),
    }
}

async fn resolve_effective_pull_options(
    args: &PullArgs,
    branch: Option<&str>,
) -> Result<EffectivePullOptions, PullError> {
    // ADR-PL-02 / ADR-PL-03 (Git `builtin/pull.c:1048-1068`):
    // 1. Resolve explicit CLI rebase and fast-forward policies (last-one-wins).
    let cli_rebase = resolve_cli_rebase(args)?;
    let cli_ff = if args.ff_only {
        Some(FastForwardPolicy::Only)
    } else if args.no_ff {
        Some(FastForwardPolicy::NoFf)
    } else if args.ff {
        Some(FastForwardPolicy::Allow)
    } else {
        None
    };

    // 2. When no CLI fast-forward flag was given, read `pull.ff`; any CLI
    //    `--rebase[=<mode>]`/`--no-rebase` relaxes `pull.ff=only` to `--ff`.
    let configured_pull_ff = if cli_ff.is_none() {
        configured_pull_ff_explicit().await?
    } else {
        None
    };
    let pull_ff_explicit = match cli_ff {
        Some(policy) => Some(policy),
        None => configured_pull_ff.map(|configured| {
            if cli_rebase.is_some() && configured == FastForwardPolicy::Only {
                FastForwardPolicy::Allow
            } else {
                configured
            }
        }),
    };

    // 3. When no CLI rebase flag was given, read `branch.<name>.rebase` (when
    //    on a branch) then `pull.rebase`; merge-only flags (`--ff`, `--no-ff`,
    //    `--squash`, `--no-commit`, `--commit`) do not override configured rebase.
    let configured_rebase_explicit = if cli_rebase.is_none() {
        configured_pull_rebase_explicit(branch).await?
    } else {
        None
    };
    let requested_rebase = match cli_rebase {
        Some(mode) => mode,
        None => configured_rebase_explicit.unwrap_or(RebaseMode::False),
    };

    // 4. `--ff-only` (CLI or unrelaxed `pull.ff=only`) forces fast-forward
    //    merge dispatch; otherwise `requested_rebase` decides the mode.
    //    (`merge.ff=only` does NOT override `pull.rebase`.)
    let rebase_mode = if pull_ff_explicit == Some(FastForwardPolicy::Only) {
        RebaseMode::False
    } else {
        requested_rebase
    };

    // 5. When dispatching to merge and neither CLI `--ff`/`--no-ff`/`--ff-only`
    //    nor `pull.ff` was configured, inherit `merge.ff` (Git `t7601` parity).
    let (ff_only, no_ff) = if rebase_mode.is_enabled() {
        (false, false)
    } else {
        let opt_ff = match pull_ff_explicit {
            Some(policy) => policy,
            None => configured_merge_ff().await?,
        };
        match opt_ff {
            FastForwardPolicy::Allow => (false, false),
            FastForwardPolicy::NoFf => (false, true),
            FastForwardPolicy::Only => (true, false),
        }
    };

    let reconciliation_configured = cli_rebase.is_some()
        || cli_ff.is_some()
        || configured_pull_ff.is_some()
        || configured_rebase_explicit.is_some()
        || args.squash
        || args.no_commit
        || args.commit
        || args.allow_unrelated_histories;

    Ok(EffectivePullOptions {
        requested_rebase,
        rebase_mode,
        ff_only,
        no_ff,
        reconciliation_configured,
    })
}

async fn configured_pull_rebase_explicit(
    branch: Option<&str>,
) -> Result<Option<RebaseMode>, PullError> {
    if let Some(branch_name) = branch {
        let branch_key = format!("branch.{branch_name}.rebase");
        if let Some(value) = read_pull_config(&branch_key).await? {
            return parse_config_rebase_mode(&branch_key, &value).map(Some);
        }
    }
    if let Some(value) = read_pull_config("pull.rebase").await? {
        return parse_config_rebase_mode("pull.rebase", &value).map(Some);
    }
    Ok(None)
}

async fn configured_pull_ff_explicit() -> Result<Option<FastForwardPolicy>, PullError> {
    let Some(value) = read_pull_config("pull.ff").await? else {
        return Ok(None);
    };
    parse_ff_policy_value("pull.ff", &value).map(Some)
}

async fn configured_merge_ff() -> Result<FastForwardPolicy, PullError> {
    let Some(value) = read_pull_config("merge.ff").await? else {
        return Ok(FastForwardPolicy::Allow);
    };
    parse_ff_policy_value("merge.ff", &value)
}

fn parse_ff_policy_value(key: &str, value: &str) -> Result<FastForwardPolicy, PullError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(FastForwardPolicy::Allow),
        "false" | "no" | "off" | "0" => Ok(FastForwardPolicy::NoFf),
        "only" => Ok(FastForwardPolicy::Only),
        _ => Err(PullError::InvalidConfig {
            key: key.to_string(),
            value: value.to_string(),
            expected: "true, false, or only",
        }),
    }
}

async fn read_pull_config(key: &str) -> Result<Option<String>, PullError> {
    read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
        .await
        .map_err(|error| PullError::ConfigRead {
            key: key.to_string(),
            detail: format!("{error:#}"),
        })
}

fn parse_config_rebase_mode(key: &str, value: &str) -> Result<RebaseMode, PullError> {
    match parse_rebase_value(value, RebaseValueSource::Config) {
        ParsedRebaseValue::False => Ok(RebaseMode::False),
        ParsedRebaseValue::True => Ok(RebaseMode::True),
        ParsedRebaseValue::Merges => Ok(RebaseMode::Merges),
        ParsedRebaseValue::Interactive => Ok(RebaseMode::Interactive),
        ParsedRebaseValue::Invalid => Err(PullError::InvalidConfig {
            key: key.to_string(),
            value: value.to_string(),
            expected: "a Git boolean",
        }),
    }
}

async fn resolve_pull_target(
    args: &PullArgs,
    branch: Option<String>,
    rebase: bool,
) -> Result<ResolvedPullTarget, PullError> {
    match (&args.repository, args.refspec.as_slice()) {
        (Some(remote), refspecs) if !refspecs.is_empty() => {
            let positive_count = refspecs
                .iter()
                .filter(|refspec| !refspec.starts_with('^'))
                .count();
            if positive_count > 1 {
                return Err(PullError::UnsupportedRefspecCombination);
            }
            let (remote_config, is_anonymous) = resolve_remote_config(remote).await?;
            let Some(refspec) = refspecs
                .iter()
                .find(|refspec| !refspec.starts_with('^'))
            else {
                return Ok(ResolvedPullTarget {
                    branch,
                    upstream: remote.to_string(),
                    fetch_target: PullFetchTarget::NegativeOnly {
                        fetch_refspecs: refspecs.to_vec(),
                    },
                    remote_config,
                });
            };
            // Explicit `<src>:<dst>` refspecs (both branch and tag sources) write
            // their requested `<dst>` local ref; integrate that written ref directly
            // instead of treating `<src>:<dst>` as a single branch name (`ADR-I997-02`).
            let body = refspec.strip_prefix('+').unwrap_or(refspec);
            if let Some((source_raw, destination_raw)) = body.split_once(':') {
                let source_is_tag = source_raw.starts_with("refs/tags/");
                let merge_target =
                    if destination_raw.starts_with("refs/") || destination_raw == "HEAD" {
                        destination_raw.to_string()
                    } else if ["heads/", "tags/", "remotes/"]
                        .iter()
                        .any(|prefix| destination_raw.starts_with(prefix))
                    {
                        format!("refs/{destination_raw}")
                    } else if source_is_tag {
                        format!("refs/tags/{destination_raw}")
                    } else {
                        format!("refs/heads/{destination_raw}")
                    };
                let display_source = source_raw
                    .strip_prefix("refs/heads/")
                    .or_else(|| source_raw.strip_prefix("refs/tags/"))
                    .unwrap_or(source_raw);
                let upstream = format!("{remote}/{display_source}");
                return Ok(ResolvedPullTarget {
                    branch,
                    upstream,
                    fetch_target: PullFetchTarget::Branch {
                        fetch_refspecs: refspecs.to_vec(),
                        rebase_target: merge_target.clone(),
                        merge_target,
                        suppress_tracking: false,
                        explicit_destination: true,
                    },
                    remote_config,
                });
            }
            let remote_branch = normalize_remote_branch_name(refspec);
            let upstream = format!("{remote}/{remote_branch}");
            // Anonymous destination-less pulls suppress `refs/remotes/*`
            // (`FETCH_HEAD`-only, matching Git) and integrate the fetched
            // commit OID returned via `untracked_oid` (also passed to
            // `pre-rebase` hooks), while configured remotes keep
            // `<remote>/<branch>` for `rebase_target` so `pre-rebase` hooks
            // receive the configured tracking ref name (issues/532 PL-01).
            let merge_target = format!("refs/remotes/{}/{remote_branch}", remote_config.name);
            let rebase_target = if is_anonymous {
                merge_target.clone()
            } else {
                upstream.clone()
            };
            Ok(ResolvedPullTarget {
                branch,
                upstream,
                fetch_target: PullFetchTarget::Branch {
                    fetch_refspecs: refspecs.to_vec(),
                    merge_target,
                    rebase_target,
                    suppress_tracking: is_anonymous,
                    explicit_destination: false,
                },
                remote_config,
            })
        }
        (Some(remote), []) => {
            let (remote_config, is_anonymous) = resolve_remote_config(remote).await?;
            if is_anonymous {
                // ADR-PL-07 / PL-10: anonymous repository without refspec pulls
                // the remote's advertised `HEAD` without writing tracking refs.
                return Ok(ResolvedPullTarget {
                    branch,
                    upstream: format!("{remote}/HEAD"),
                    fetch_target: PullFetchTarget::RemoteHead,
                    remote_config,
                });
            }
            let Some(branch_name) = branch else {
                return Err(PullError::DetachedHeadNoTarget { rebase });
            };
            Ok(ResolvedPullTarget {
                branch: Some(branch_name.clone()),
                upstream: remote.to_string(),
                fetch_target: PullFetchTarget::ConfiguredRemoteDefault {
                    remote_name: remote.to_string(),
                    branch_name,
                },
                remote_config,
            })
        }
        (None, []) => {
            let Some(branch_name) = branch else {
                return Err(PullError::DetachedHeadNoTarget { rebase });
            };
            let Some(branch_config) = ConfigKv::branch_config(&branch_name).await.ok().flatten()
            else {
                return Err(no_tracking_error(&branch_name, rebase).await);
            };
            if branch_config.remote == "." {
                // Local upstream (issues/480 HP-16): merge or rebase the local
                // branch pointed to by `branch.<b>.merge` directly, without a
                // network fetch.
                let merge_short = branch_config
                    .merge
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&branch_config.merge)
                    .to_string();
                let (remote_config, _) = resolve_remote_config(".").await?;
                let merge_target = format!("refs/heads/{merge_short}");
                return Ok(ResolvedPullTarget {
                    branch: Some(branch_name),
                    upstream: format!("./{merge_short}"),
                    fetch_target: PullFetchTarget::Branch {
                        fetch_refspecs: vec![merge_short],
                        rebase_target: merge_target.clone(),
                        merge_target,
                        suppress_tracking: true,
                        explicit_destination: false,
                    },
                    remote_config,
                });
            }
            let remote_config = ConfigKv::remote_config(&branch_config.remote)
                .await
                .ok()
                .flatten()
                .ok_or_else(|| PullError::RemoteNotFound(branch_config.remote.clone()))?;
            // `branch.<name>.merge` is a full ref (`refs/heads/main`). The
            // fetch phase takes a short branch name, and the tracking ref must
            // be `refs/remotes/<remote>/main`, not a doubled full ref.
            let remote_branch = branch_config
                .merge
                .strip_prefix("refs/heads/")
                .unwrap_or(&branch_config.merge)
                .to_string();
            let upstream = format!("{}/{}", branch_config.remote, remote_branch);
            if fetch::configured_fetch_has_negative_refspecs(&branch_config.remote)
                .await
                .map_err(PullError::Fetch)?
            {
                // A no-argument configured pull is not an explicit source: its
                // configured negatives must filter the complete configured fetch.
                // Keep the legacy single-branch path when no negatives exist so
                // positive-only pull behavior remains unchanged.
                return Ok(ResolvedPullTarget {
                    branch: Some(branch_name.clone()),
                    upstream,
                    fetch_target: PullFetchTarget::ConfiguredRemoteDefault {
                        remote_name: branch_config.remote.clone(),
                        branch_name,
                    },
                    remote_config,
                });
            }
            Ok(ResolvedPullTarget {
                branch: Some(branch_name),
                upstream: upstream.clone(),
                fetch_target: PullFetchTarget::Branch {
                    fetch_refspecs: vec![remote_branch.clone()],
                    merge_target: format!(
                        "refs/remotes/{}/{}",
                        branch_config.remote, remote_branch
                    ),
                    rebase_target: upstream,
                    suppress_tracking: false,
                    explicit_destination: false,
                },
                remote_config,
            })
        }
        (None, _) => unreachable!("clap requires repository when refspec is provided"),
    }
}

/// Resolve a pull repository argument to a remote config. A configured remote
/// wins; otherwise an anonymous local-path / URL spec yields a synthetic
/// `RemoteConfig` (with a refname-safe single-component name), which makes the
/// pull merge `FETCH_HEAD` instead of a tracking ref (issues/480 HP-06).
async fn resolve_remote_config(remote: &str) -> Result<(RemoteConfig, bool), PullError> {
    if let Some(cfg) = ConfigKv::remote_config(remote).await.ok().flatten() {
        return Ok((cfg, false));
    }
    if repository_arg::is_anonymous_repository_spec(remote) {
        let name = repository_arg::anonymous_remote_name(remote);
        return Ok((
            RemoteConfig {
                name,
                url: remote.to_string(),
            },
            true,
        ));
    }
    Err(PullError::RemoteNotFound(remote.to_string()))
}

async fn no_tracking_error(branch: &str, rebase: bool) -> PullError {
    PullError::NoTrackingInfo {
        branch: branch.to_string(),
        advice_remote: single_remote_for_tracking_advice().await,
        rebase,
    }
}

async fn single_remote_for_tracking_advice() -> Option<String> {
    let remotes = ConfigKv::all_remote_configs().await.ok()?;
    if remotes.len() == 1 {
        remotes.into_iter().next().map(|remote| remote.name)
    } else {
        None
    }
}

fn format_detached_head_advice(rebase: bool) -> String {
    let action = if rebase {
        "rebase against"
    } else {
        "merge with"
    };
    format!(
        concat!(
            "You are not currently on a branch.\n",
            "Please specify which branch you want to {action}.\n",
            "See git-pull(1) for details.\n\n",
            "    libra pull <remote> <branch>"
        ),
        action = action,
    )
}

fn format_no_tracking_advice(branch: &str, advice_remote: Option<&str>, rebase: bool) -> String {
    let action = if rebase {
        "rebase against"
    } else {
        "merge with"
    };
    let upstream = advice_remote
        .map(|remote| format!("{remote}/<branch>"))
        .unwrap_or_else(|| "<remote>/<branch>".to_string());

    format!(
        concat!(
            "There is no tracking information for the current branch.\n",
            "Please specify which branch you want to {action}.\n",
            "See git-pull(1) for details.\n\n",
            "    libra pull <remote> <branch>\n\n",
            "If you wish to set tracking information for this branch you can do so with:\n\n",
            "    libra branch --set-upstream-to={upstream} {branch}"
        ),
        action = action,
        upstream = upstream,
        branch = branch,
    )
}

fn child_output_for_pull(output: &OutputConfig) -> OutputConfig {
    let mut child = output.clone();
    if output.is_json() || output.quiet {
        child.progress = ProgressMode::None;
        child.progress_preference = crate::utils::output::ProgressPreference::None;
    }
    child
}

fn emit_pull_fetch_report<W: Write>(
    err_writer: &mut W,
    fetch: &PullFetchResult,
    verbose: bool,
) -> CliResult<()> {
    let mut lines: Vec<&str> = Vec::new();
    for line in &fetch.direct_fetch_head_lines {
        lines.push(line.as_str());
    }
    for line in &fetch.ref_update_lines {
        lines.push(line.as_str());
    }
    if verbose {
        for line in &fetch.verbose_up_to_date_lines {
            lines.push(line.as_str());
        }
    }
    if lines.is_empty() {
        return Ok(());
    }
    let display = fetch.display_remote.as_deref().unwrap_or(&fetch.url);
    writeln!(err_writer, "From {display}")
        .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
    for line in lines {
        writeln!(err_writer, "{line}")
            .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
    }
    Ok(())
}

fn render_pull_output(result: &PullOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("pull", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    // ADR-PL-05 / PL-06 / DEFER-PL-08 / DEFER-PL-10: fetch report (`From <url>`,
    // `FETCH_HEAD` lines, ref updates, and `-v` `= [up to date]` lines) and
    // rebase completion summaries go to stderr; merge summaries and
    // fast-forward / up-to-date summaries go to stdout; initial pulls onto an
    // unborn branch (`merge.old_commit` is `None`) print no merge summary.
    let stderr = std::io::stderr();
    let mut err_writer = stderr.lock();
    emit_pull_fetch_report(&mut err_writer, &result.fetch, result.verbose)?;

    if let Some(rebase) = &result.rebase {
        let stdout = std::io::stdout();
        let mut out_writer = stdout.lock();
        render_pull_rebase_summary(
            &mut out_writer,
            &mut err_writer,
            result.branch.as_deref(),
            &result.upstream,
            rebase,
        )?;
        return Ok(());
    }

    drop(err_writer);

    let Some(merge) = &result.merge else {
        return Ok(());
    };

    if !merge.up_to_date && merge.old_commit.is_none() {
        return Ok(());
    }

    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if merge.up_to_date {
        writeln!(writer, "Already up to date.")
            .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
        return Ok(());
    }

    if let (Some(old), Some(new)) = (&merge.old_commit, &merge.commit) {
        writeln!(writer, "Updating {}..{}", short_oid(old), short_oid(new))
            .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
    }
    match merge.strategy.as_str() {
        "three-way" => writeln!(writer, "Merge made by the 'three-way' strategy."),
        _ => writeln!(writer, "Fast-forward"),
    }
    .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
    if merge.files_changed > 0 {
        let noun = if merge.files_changed == 1 {
            "file"
        } else {
            "files"
        };
        writeln!(writer, " {} {} changed", merge.files_changed, noun)
            .map_err(|error| CliError::io(format!("failed to write pull summary: {error}")))?;
    }
    Ok(())
}

fn render_pull_rebase_summary<WO: Write, WE: Write>(
    out_writer: &mut WO,
    err_writer: &mut WE,
    branch: Option<&str>,
    upstream: &str,
    rebase: &PullRebaseResult,
) -> CliResult<()> {
    let map_io_err =
        |error: std::io::Error| CliError::io(format!("failed to write pull summary: {error}"));
    if rebase.up_to_date {
        writeln!(
            out_writer,
            "Current branch is already up to date with '{upstream}'."
        )
        .map_err(map_io_err)?;
        return Ok(());
    }
    match rebase.status.as_str() {
        "already-up-to-date" | "no-commits" => {
            writeln!(
                out_writer,
                "Current branch is already up to date with '{upstream}'."
            )
            .map_err(map_io_err)?;
        }
        "fast-forwarded" => {
            writeln!(
                out_writer,
                "Fast-forwarded onto '{upstream}' ({}..{}).",
                short_oid(&rebase.old_commit),
                short_oid(&rebase.commit),
            )
            .map_err(map_io_err)?;
        }
        _ => {
            match branch.filter(|name| *name != rebase::DETACHED_HEAD_NAME) {
                Some(branch_name) => writeln!(
                    err_writer,
                    "Successfully rebased and updated refs/heads/{branch_name}.",
                ),
                None => writeln!(
                    err_writer,
                    "Successfully rebased and updated detached HEAD."
                ),
            }
            .map_err(map_io_err)?;
        }
    }
    Ok(())
}

fn short_oid(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

fn normalize_remote_branch_name(branch: &str) -> String {
    branch
        .strip_prefix("refs/heads/")
        .unwrap_or(branch)
        .to_string()
}

fn map_fetch_error_to_cli(error: &fetch::FetchError) -> CliError {
    match error {
        fetch::FetchError::InvalidRemoteSpec { kind, reason, .. } => match kind {
            fetch::RemoteSpecErrorKind::MissingLocalRepo => {
                CliError::fatal(reason.clone()).with_stable_code(StableErrorCode::RepoNotFound)
            }
            fetch::RemoteSpecErrorKind::InvalidLocalRepo
            | fetch::RemoteSpecErrorKind::MalformedUrl
            | fetch::RemoteSpecErrorKind::UnsupportedScheme => {
                CliError::command_usage(reason.clone())
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
        },
        fetch::FetchError::Discovery { source, .. } => {
            map_fetch_discovery_error(error.to_string(), source)
        }
        fetch::FetchError::ShallowAdvertisementChanged { .. } => {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry after the remote repository stops changing")
        }
        fetch::FetchError::InvalidShallowResponse { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("fix or deepen the remote shallow repository and retry"),
        fetch::FetchError::InvalidAdvertisedShallowBoundary { .. } =>
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("reduce advertised refs or fix and deepen the remote shallow repository"),
        fetch::FetchError::IncompleteFetchedHistory { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("retry the pull or use a Git server with consistent shallow history"),
        fetch::FetchError::FetchObjects { source, .. }
            if crate::internal::protocol::is_missing_shallow_capability(source) =>
        {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("use a Git server that advertises shallow support")
        }
        fetch::FetchError::FetchObjects { source, .. }
            if crate::internal::protocol::is_shallow_advertisement_changed(source) =>
        {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("retry after the remote repository stops changing")
        }
        fetch::FetchError::FetchObjects { source, .. }
            if let Some(failure) =
                crate::internal::protocol::ssh_client::ssh_connection_failed(source) =>
        {
            CliError::fatal(failure.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint(libra_protocol::root_internal::ssh_connection_failed_hint(failure))
        }
        fetch::FetchError::FetchObjects { source, .. } if fetch::is_pkt_line_io_error(source) => {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
        }
        fetch::FetchError::FetchObjects { source, .. } => map_fetch_io_error(
            error.to_string(),
            source,
            StableErrorCode::NetworkUnavailable,
        )
        .with_hint("check network connectivity and retry"),
        fetch::FetchError::PacketRead { source } => {
            if fetch::is_pkt_line_io_error(source) {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::NetworkProtocol)
            } else {
                CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::NetworkUnavailable)
                    .with_hint("check network connectivity and retry")
            }
        }
        fetch::FetchError::RemoteBranchNotFound { .. } => {
            CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("verify the remote branch name and try again")
        }
        fetch::FetchError::InvalidRefspec { .. } => CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        fetch::FetchError::TagConflict { tags } => {
            CliError::failure(format!("refusing to clobber the existing tag(s): {tags}"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint(
                    "run 'libra fetch --force' to overwrite the local tag, or pull with an explicit '+<src>:<dst>' refspec",
                )
        }
        fetch::FetchError::ConfigRead { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        fetch::FetchError::ObjectFormatMismatch { remote, local } => {
            let mut err = CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid);
            if matches!(local, git_internal::hash::HashKind::Blake3)
                || matches!(remote, git_internal::hash::HashKind::Blake3)
            {
                err = err.with_hint(
                    "BLAKE3 object format is a Libra extension; standard Git does not support blake3",
                );
            }
            err
        }
        fetch::FetchError::IncompletePack { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::NetworkProtocol)
            .with_hint("the connection dropped mid-transfer — retry the pull"),
        fetch::FetchError::InvalidPktHeader { .. }
        | fetch::FetchError::RemoteSideband { .. }
        | fetch::FetchError::ChecksumMismatch
        | fetch::FetchError::IndexPack { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::NetworkProtocol)
        }
        fetch::FetchError::ObjectsDirNotFound { .. }
        | fetch::FetchError::TagObjectProbe { .. }
        | fetch::FetchError::StorageConfig { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        fetch::FetchError::LazyObjectProbe { source, .. } => {
            fetch::map_lazy_object_probe_error(error, source)
        }
        fetch::FetchError::PackDirCreate { .. }
        | fetch::FetchError::PackWrite { .. }
        | fetch::FetchError::UpdateRefs { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
        }
        fetch::FetchError::RefUpdateRejected { message } => {
            let sanitized = message
                .replace(
                    "requires '+' in the refspec or --force",
                    "requires '+' in the refspec (or run 'libra fetch --force' first)",
                )
                .replace(
                    "(use --force to overwrite)",
                    "(run 'libra fetch --force' to overwrite)",
                );
            CliError::conflict(format!("fetch destination update rejected: {sanitized}"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        }
        fetch::FetchError::UnsupportedShallowLocalLibra => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "omit --depth for local Libra upstreams, or pull from a Git remote that \
                 negotiates shallow boundaries",
            ),
        fetch::FetchError::LocalState { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
        }
        fetch::FetchError::UnsupportedLocalGitSha256 => fetch::map_unsupported_local_git_sha256(),
        fetch::FetchError::GitSourceConfig(error) => fetch::map_git_source_config_error(error),
        fetch::FetchError::PartialCloneRollbackFailed {
            remote,
            written_keys,
            ..
        } => fetch::map_partial_clone_rollback_error(error, remote, written_keys),
    }
}

fn map_fetch_discovery_error(message: String, source: &GitError) -> CliError {
    match source {
        GitError::UnAuthorized(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::AuthPermissionDenied)
            .with_hint("check SSH key / HTTP credentials and repository access rights"),
        GitError::NetworkError(detail) if detail.starts_with(PKT_LINE_PROTOCOL_ERROR_PREFIX) => {
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
        }
        GitError::NetworkError(detail)
            if crate::internal::protocol::is_protocol_v2_unsupported(detail) =>
        {
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint(crate::internal::protocol::PROTOCOL_V2_UNSUPPORTED_HINT)
        }
        GitError::IOError(error)
            if crate::internal::protocol::ssh_client::is_ssh_public_key_authentication_failed(error) =>
        {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthPermissionDenied)
                .with_hint(crate::internal::protocol::ssh_client::SSH_PUBLIC_KEY_AUTHENTICATION_HINT)
        }
        GitError::IOError(error)
            if let Some(failure) =
                crate::internal::protocol::ssh_client::ssh_connection_failed(error) =>
        {
            CliError::fatal(failure.to_string())
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint(libra_protocol::root_internal::ssh_connection_failed_hint(failure))
        }
        GitError::IOError(error)
            if let Some(config_error) = error.get_ref().and_then(|inner| {
                inner.downcast_ref::<crate::internal::protocol::local_client::GitSourceConfigError>()
            }) =>
        {
            fetch::map_git_source_config_error(config_error)
        }
        GitError::IOError(error) if fetch::is_pkt_line_io_error(error) => {
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_hint("check that the remote serves Git data and that a proxy has not altered the response")
        }
        GitError::NetworkError(_) => CliError::fatal(message)
            .with_stable_code(StableErrorCode::NetworkUnavailable)
            .with_hint("check network connectivity and retry"),
        GitError::IOError(error) => {
            map_fetch_io_error(message, error, StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity and retry")
        }
        _ => CliError::fatal(message).with_stable_code(StableErrorCode::NetworkProtocol),
    }
}

fn map_fetch_io_error(
    message: String,
    error: &std::io::Error,
    default_code: StableErrorCode,
) -> CliError {
    if is_timeout_io_error(error) {
        CliError::fatal(message).with_stable_code(StableErrorCode::NetworkUnavailable)
    } else {
        CliError::fatal(message).with_stable_code(default_code)
    }
}

fn is_timeout_io_error(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::TimedOut {
        return true;
    }
    let lower = error.to_string().to_lowercase();
    lower.contains("timeout") || lower.contains("timed out")
}

fn map_merge_error_to_cli(error: &merge::PullMergeError) -> CliError {
    match error {
        merge::PullMergeError::MissingAction | merge::PullMergeError::ConflictingAction => {
            CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        }
        merge::PullMergeError::SparseMergeUnsupported => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::Unsupported),
        merge::PullMergeError::MergePrefetchFailed(detail) => {
            CliError::failure(format!("{error}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        merge::PullMergeError::InvalidTarget(..) => CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidTarget),
        merge::PullMergeError::InvalidOptions(_) => CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        merge::PullMergeError::TargetLoad { .. }
        | merge::PullMergeError::CurrentLoad { .. }
        | merge::PullMergeError::History(..)
        | merge::PullMergeError::TreeLoad { .. }
        | merge::PullMergeError::ObjectLoad { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
        }
        merge::PullMergeError::UnrelatedHistories => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "pass --allow-unrelated-histories to pull if the histories should be joined",
                )
        }
        merge::PullMergeError::VirtualAncestorTooDeep
        | merge::PullMergeError::VirtualAncestorTooWide { .. } => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::Unsupported)
            .with_hint(
                "merge the branches' common ancestors together first, so the history has a single merge base",
            )
            .with_hint("or pull with --rebase, which replays commits one at a time"),
        merge::PullMergeError::TwoHeadOnlyStrategyFailed { .. } => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2)
        }
        merge::PullMergeError::ExternalStrategyFailed { .. } => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(1)
        }
        merge::PullMergeError::ExternalStrategyUnhandled { .. } => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_exit_code(2)
        }
        merge::PullMergeError::NoStrategyHandled => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(2),
        merge::PullMergeError::GitlinkUnsupported(..) => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::Unsupported)
            .with_hint(
                "submodule merging is a permanent non-goal; resolve the submodule pointer outside Libra",
            )
            .with_hint(
                "or drop the gitlink entry from the branches being merged so no submodule decision is needed",
            ),
        merge::PullMergeError::NonFastForward {
            show_advice: true, ..
        } => CliError::fatal(
            "Not possible to fast-forward, aborting.\n\nDiverging branches can't be fast-forwarded, you need to either:\n\n  git merge --no-ff\n  git rebase\n",
        )
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint("run 'libra pull' without --ff-only to allow a merge commit")
        .with_hint("or run 'libra pull --rebase' to replay local commits"),
        merge::PullMergeError::NonFastForward {
            show_advice: false, ..
        } => CliError::fatal("Not possible to fast-forward, aborting.")
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        merge::PullMergeError::Conflicts { squash: true, .. } => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(1)
            .with_hint("resolve conflicts, stage the resolved paths with 'libra add', then run 'libra commit'"),
        merge::PullMergeError::Conflicts { squash: false, .. } => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(1)
            .with_hint("resolve conflicts, then run 'libra merge --continue'")
            .with_hint("or run 'libra merge --abort' to restore the pre-merge state"),
        merge::PullMergeError::FastForwardRefusal(..) => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(1),
        merge::PullMergeError::ContinueDirty => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked),
        merge::PullMergeError::DirtyOverlap { .. }
        | merge::PullMergeError::DirtyStaged { .. }
        | merge::PullMergeError::OctopusMergeFailed
        | merge::PullMergeError::UntrackedOverwrite { .. }
        | merge::PullMergeError::UntrackedDirectoryOverwrite { .. }
        | merge::PullMergeError::MergeInProgress
        | merge::PullMergeError::UnresolvedConflicts => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_exit_code(2),
        merge::PullMergeError::NoMergeInProgress => {
            CliError::failure(error.to_string()).with_stable_code(StableErrorCode::RepoStateInvalid)
        }
        merge::PullMergeError::RestartWithoutConflicts => {
            CliError::failure(error.to_string()).with_stable_code(StableErrorCode::RepoStateInvalid)
        }
        merge::PullMergeError::InvalidConflictStyle(..) => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("set merge.conflictStyle to 'merge' (default), 'diff3', or 'zdiff3'"),
        merge::PullMergeError::InvalidRenameConfig { .. } => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("set merge.renames to true/false and merge.renameLimit to an integer"),
        merge::PullMergeError::RenameConfigRead { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        merge::PullMergeError::ConflictStyleRead(..)
        | merge::PullMergeError::MergeDriverConfigRead(..)
        | merge::PullMergeError::RenormalizeConfigRead(..) => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        merge::PullMergeError::InvalidRenormalizeConfig(..) => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set merge.renormalize to true/false (or remove it)")
        }
        merge::PullMergeError::HistoryConfig(
            crate::command::history_config::HistoryConfigError::Read { .. },
        ) => CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed),
        merge::PullMergeError::HistoryConfig(
            crate::command::history_config::HistoryConfigError::Invalid { .. },
        ) => CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments),
        merge::PullMergeError::Autostash(..) => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::ConflictOperationBlocked)
            .with_detail("phase", "autostash"),
        merge::PullMergeError::InvalidAutostashConfig(..) => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("set merge.autostash to true/false (or remove it)"),
        merge::PullMergeError::StateLoad(..)
        | merge::PullMergeError::IndexLoad(..)
        | merge::PullMergeError::WorktreeCheck(..) => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        merge::PullMergeError::StateSave(..)
        | merge::PullMergeError::StateCleanup(..)
        | merge::PullMergeError::IndexSave(..)
        | merge::PullMergeError::TreeCreate(..)
        | merge::PullMergeError::CommitSave(..)
        | merge::PullMergeError::WorkdirReset(..) => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
        }
        merge::PullMergeError::CommitSigning(..) => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::AuthMissingCredentials)
            .with_hint("check vault configuration with 'libra config --list'"),
        // Mirrors `CommitError::IdentityMissing`: the merge commit `pull` creates
        // needs the same identity as any other commit, and fails the same way.
        merge::PullMergeError::IdentityMissing(..) => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::AuthMissingCredentials)
            .with_hint("run 'libra config --global user.name \"Your Name\"' and 'libra config --global user.email \"you@example.com\"'")
            .with_hint("omit '--global' to set the identity only in this repository."),
        merge::PullMergeError::HeadResolve(..) => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        merge::PullMergeError::HeadUpdate(..) | merge::PullMergeError::Restore(..) => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
        }
        // Signature-verification failures arise from `--verify-signatures` or
        // `merge.verifySignatures=true` on any merge-dispatched pull path
        // (including fast-forwardable rebase, ADR-PL-09 / PL-09).
        merge::PullMergeError::UnsignedMergeCommit { .. }
        | merge::PullMergeError::UntrustedMergeSignature { .. }
        | merge::PullMergeError::BadMergeSignature { .. }
        | merge::PullMergeError::SignatureCheck(..)
        | merge::PullMergeError::OctopusUnbornHead
        | merge::PullMergeError::OctopusConflict { .. } => {
            CliError::failure(error.to_string()).with_stable_code(StableErrorCode::RepoStateInvalid)
        }
        merge::PullMergeError::RepositoryHook { .. } => CliError::failure(error.to_string())
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("set LIBRA_NO_HOOKS=1 to bypass repository hooks for pull"),
        merge::PullMergeError::MessageFileWrite { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
        }
        merge::PullMergeError::MessageFileRead { .. } => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
        // `pull` never enables merge message sources, cleanup, or editing,
        // but retain a stable, actionable mapping if an internal caller does.
        merge::PullMergeError::InvalidCleanup(..) => CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("choose strip, whitespace, verbatim, scissors, or default"),
        merge::PullMergeError::EmptyMessage | merge::PullMergeError::Editor(..) => {
            CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_conflict_hints_follow_the_pending_merge_state() {
        for squash in [false, true] {
            let error = merge::PullMergeError::Conflicts {
                paths: "renamed.txt".to_string(),
                squash,
            };
            let cli = map_merge_error_to_cli(&error);
            assert_eq!(cli.stable_code(), StableErrorCode::ConflictOperationBlocked);
            let rendered = cli.render();
            assert!(rendered.contains("renamed.txt"));
            assert_eq!(rendered.contains("libra merge --continue"), !squash);
            assert_eq!(rendered.contains("libra merge --abort"), !squash);
            assert_eq!(rendered.contains("'libra commit'"), squash);
        }
    }

    #[test]
    fn merge_vault_signing_error_maps_to_actionable_auth_failure() {
        let error = merge::PullMergeError::CommitSigning("no unseal key".to_string());
        let cli = map_merge_error_to_cli(&error);
        assert_eq!(cli.stable_code(), StableErrorCode::AuthMissingCredentials);
        assert!(
            cli.render().contains("check vault configuration"),
            "merge signing failures must retain an actionable vault hint"
        );
    }

    #[test]
    fn depth_and_no_ff_flags_parse() {
        let args = PullArgs::try_parse_from(["pull", "origin", "main", "--depth", "1", "--no-ff"])
            .expect("--depth 1 --no-ff should parse");
        assert_eq!(args.depth, Some(1));
        assert!(args.no_ff);
        assert!(!args.ff);

        // Absent flags keep their defaults (merge path, full-depth fetch).
        let bare = PullArgs::try_parse_from(["pull"]).expect("bare pull should parse");
        assert_eq!(bare.depth, None);
        assert!(!bare.no_ff);
        assert!(!bare.ff);
    }

    #[test]
    fn ff_conflicts_with_no_ff() {
        // `--ff`, `--no-ff`, and `--ff-only` follow Git last-one-wins semantics
        // instead of parse-time clap conflicts (issues/532 PL-02).
        let a = PullArgs::try_parse_from(["pull", "--ff", "--no-ff"])
            .expect("--ff --no-ff should parse (last wins)");
        assert!(!a.ff && a.no_ff && !a.ff_only);
        let b = PullArgs::try_parse_from(["pull", "--no-ff", "--ff"])
            .expect("--no-ff --ff should parse (last wins)");
        assert!(b.ff && !b.no_ff && !b.ff_only);
        let c = PullArgs::try_parse_from(["pull", "--no-ff", "--ff-only"])
            .expect("--no-ff --ff-only should parse (last wins)");
        assert!(!c.ff && !c.no_ff && c.ff_only);
        let d = PullArgs::try_parse_from(["pull", "--ff-only", "--no-ff"])
            .expect("--ff-only --no-ff should parse (last wins)");
        assert!(!d.ff && d.no_ff && !d.ff_only);
        // `--no-ff`/`--ff-only` and `--rebase` parse together; Git precedence
        // is resolved in `resolve_effective_pull_options`.
        assert!(PullArgs::try_parse_from(["pull", "--no-ff", "--rebase"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--ff-only", "--rebase"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--rebase", "--ff-only"]).is_ok());
        // `DEFER-PL-04`: `--depth` combines with `--rebase` (shallow fetch then rebase),
        // and `--no-autostash` overrides `--autostash` last-one-wins (`DEFER-PL-12`).
        assert!(PullArgs::try_parse_from(["pull", "--depth", "2", "--rebase"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--depth", "2"]).is_ok());
        let no_auto = PullArgs::try_parse_from(["pull", "--autostash", "--no-autostash"])
            .expect("--autostash --no-autostash should parse");
        assert!(no_auto.no_autostash && !no_auto.autostash);
        let auto = PullArgs::try_parse_from(["pull", "--no-autostash", "--autostash"])
            .expect("--no-autostash --autostash should parse");
        assert!(auto.autostash && !auto.no_autostash);
    }

    #[test]
    fn commit_flag_conflicts_and_last_one_wins() {
        // `--commit` requests the normal commit step; a bare `--commit`
        // parses with no_commit cleared without changing fast-forward policy.
        let c = PullArgs::try_parse_from(["pull", "--commit"]).expect("--commit should parse");
        assert!(c.commit && !c.no_commit);

        // Mirrors Git: `--squash` conflicts with `--commit`/`--no-commit`,
        // while `--rebase` parses alongside all three merge-only flags
        // (issues/532 PL-03).
        assert!(PullArgs::try_parse_from(["pull", "--commit", "--squash"]).is_err());
        assert!(PullArgs::try_parse_from(["pull", "--no-commit", "--squash"]).is_err());
        assert!(PullArgs::try_parse_from(["pull", "--commit", "--rebase"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--no-commit", "--rebase"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--squash", "--rebase"]).is_ok());
        // Git accepts commit policy together with fast-forward policy, and
        // accepts ff-only with squash/no-commit. Preserve those combinations.
        assert!(PullArgs::try_parse_from(["pull", "--commit", "--ff"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--commit", "--ff-only"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--commit", "--no-ff"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--ff-only", "--squash"]).is_ok());
        assert!(PullArgs::try_parse_from(["pull", "--ff-only", "--no-commit"]).is_ok());

        // `--commit` and `--no-commit` are last-one-wins (Git semantics), so the
        // effective `no_commit` (which the merge path reads) reflects the final flag.
        let on = PullArgs::try_parse_from(["pull", "--no-commit", "--commit"])
            .expect("--no-commit --commit should parse");
        assert!(!on.no_commit, "trailing --commit must clear --no-commit");
        let off = PullArgs::try_parse_from(["pull", "--commit", "--no-commit"])
            .expect("--commit --no-commit should parse");
        assert!(off.no_commit, "trailing --no-commit must win");
    }

    #[test]
    fn test_map_fetch_discovery_error_unauthorized_matches_clone() {
        let cli = map_fetch_discovery_error(
            "remote discovery failed".to_string(),
            &GitError::UnAuthorized("permission denied".to_string()),
        );

        assert_eq!(cli.stable_code(), StableErrorCode::AuthPermissionDenied);
    }

    #[test]
    fn changed_http_shallow_boundary_keeps_network_protocol_code() {
        let error = fetch::FetchError::ShallowAdvertisementChanged {
            remote: "https://example.test/repo.git".to_string(),
        };
        let cli = map_fetch_error_to_cli(&error);
        assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
    }

    #[test]
    fn shallow_fetch_protocol_errors_keep_network_protocol_code() {
        use crate::internal::protocol::{ChangedShallowAdvertisement, MissingShallowCapability};

        for error in [
            fetch::FetchError::InvalidShallowResponse {
                reason: "invalid object ID".to_string(),
            },
            fetch::FetchError::InvalidAdvertisedShallowBoundary {
                reason: "commit exceeds size limit".to_string(),
            },
            fetch::FetchError::IncompleteFetchedHistory {
                message: "missing parent".to_string(),
            },
            fetch::FetchError::FetchObjects {
                remote: "origin".to_string(),
                source: std::io::Error::other(MissingShallowCapability),
            },
            fetch::FetchError::FetchObjects {
                remote: "origin".to_string(),
                source: std::io::Error::other(ChangedShallowAdvertisement),
            },
        ] {
            let cli = map_fetch_error_to_cli(&error);
            assert_eq!(cli.stable_code(), StableErrorCode::NetworkProtocol);
            assert_eq!(cli.stable_code().as_str(), "LBR-NET-002");
            assert!(!cli.hints().is_empty());
        }
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`PullError`]. These strings are used as the
    /// `CliError` message via `From<PullError> for CliError` and
    /// surface in both human and `--json` envelopes.
    ///
    /// Source-chained variants (Fetch, Merge) wrap upstream
    /// FetchError / PullMergeError types and are intentionally
    /// skipped — their `{0}` slot is owned by the wrapped error.
    #[test]
    fn pull_error_display_pins_static_message_variants() {
        assert_eq!(
            PullError::NotOnBranch.to_string(),
            "you are not currently on a branch",
        );
        assert_eq!(
            PullError::NoTrackingInfo {
                branch: "main".to_string(),
                advice_remote: None,
                rebase: false,
            }
            .to_string(),
            "there is no tracking information for the current branch",
        );
        assert_eq!(
            PullError::RemoteNotFound("origin".to_string()).to_string(),
            "remote 'origin' not found",
        );
        assert_eq!(
            PullError::LocalUpstream {
                branch: "alpha".to_string(),
            }
            .to_string(),
            "cannot pull: branch 'alpha' tracks a local upstream; \
             network commands do not operate on local upstreams (issues/480 HP-16)",
        );
        assert_eq!(
            PullError::RebaseUnstagedChanges.to_string(),
            "cannot pull with rebase: You have unstaged changes.",
        );
        assert_eq!(
            PullError::RebaseUncommittedChanges.to_string(),
            "cannot pull with rebase: Your index contains uncommitted changes.",
        );
    }

    #[tokio::test]
    async fn pull_rebase_and_ff_precedence_matrix() {
        let repo = tempfile::tempdir().expect("temp");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = crate::utils::test::ChangeDirGuard::new(repo.path());

        let mut args = PullArgs::make(None, None);
        args.rebase = Some("true".to_string());
        args.no_ff = true;
        let effective = resolve_effective_pull_options(&args, Some("main"))
            .await
            .expect("rebase wins over --no-ff");
        assert!(effective.rebase() && effective.requested_rebase.is_enabled());

        args.ff_only = true;
        let effective = resolve_effective_pull_options(&args, Some("main"))
            .await
            .expect("ff-only wins over rebase");
        assert!(
            !effective.rebase() && effective.ff_only && effective.requested_rebase.is_enabled()
        );
        assert_eq!(resolved_pull_mode(&args).await, Some(false));

        ConfigKv::set("pull.rebase", "true", false)
            .await
            .expect("set pull.rebase");
        let mut args = PullArgs::make(None, None);
        args.no_ff = true;
        let effective = resolve_effective_pull_options(&args, Some("main"))
            .await
            .expect("configured rebase wins over --no-ff");
        assert!(
            effective.rebase() && effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );

        let mut squash_args = PullArgs::make(None, None);
        squash_args.squash = true;
        let effective = resolve_effective_pull_options(&squash_args, Some("main"))
            .await
            .expect("configured rebase wins over --squash");
        assert!(
            effective.rebase() && effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );

        ConfigKv::set("pull.ff", "only", false)
            .await
            .expect("set pull.ff");
        let effective = resolve_effective_pull_options(&PullArgs::make(None, None), Some("main"))
            .await
            .expect("ff-only config wins over pull.rebase");
        assert!(
            !effective.rebase() && effective.ff_only && effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );

        let mut cli_no_rebase = PullArgs::make(None, None);
        cli_no_rebase.no_rebase = true;
        let effective = resolve_effective_pull_options(&cli_no_rebase, Some("main"))
            .await
            .expect("CLI --no-rebase relaxes pull.ff=only");
        assert!(
            !effective.rebase()
                && !effective.ff_only
                && !effective.no_ff
                && !effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );

        let mut cli_rebase = PullArgs::make(None, None);
        cli_rebase.rebase = Some("true".to_string());
        let effective = resolve_effective_pull_options(&cli_rebase, Some("main"))
            .await
            .expect("CLI --rebase relaxes pull.ff=only");
        assert!(
            effective.rebase() && !effective.ff_only && effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );

        ConfigKv::set("pull.rebase", "false", false)
            .await
            .expect("disable rebase");
        ConfigKv::unset("pull.ff").await.expect("unset pull.ff");
        let mut args = PullArgs::make(None, None);
        args.no_ff = true;
        let effective = resolve_effective_pull_options(&args, Some("main"))
            .await
            .expect("ff flags decide");
        assert!(
            !effective.rebase() && effective.no_ff && !effective.requested_rebase.is_enabled(),
            "{effective:?}"
        );
    }

    #[test]
    fn ssh_policy_config_error_mapping_pull() {
        let read_err = fetch::SshHostKeyPolicyError::ReadFailed {
            scope: fetch::SshPolicyScope::Global,
        };
        let cli_read = map_fetch_error_to_cli(&fetch::FetchError::ConfigRead {
            key: read_err.key().to_string(),
            message: read_err.to_string(),
        });
        assert_eq!(cli_read.stable_code(), StableErrorCode::IoReadFailed);
        assert_ne!(cli_read.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_read.message().contains("ssh.strictHostKeyChecking"));
        assert!(cli_read.message().contains("global config"));
        let json_read: serde_json::Value =
            serde_json::from_str(&cli_read.render_json()).expect("valid json");
        assert_eq!(json_read["error_code"], "LBR-IO-001");

        let invalid_err = fetch::SshHostKeyPolicyError::InvalidValue {
            scope: fetch::SshPolicyScope::Env,
        };
        let cli_invalid = map_fetch_error_to_cli(&fetch::FetchError::ConfigRead {
            key: invalid_err.key().to_string(),
            message: invalid_err.to_string(),
        });
        assert_ne!(cli_invalid.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(cli_invalid.message().contains("ssh.strictHostKeyChecking"));
        assert!(
            cli_invalid
                .message()
                .contains("LIBRA_SSH_STRICT_HOST_KEY_CHECKING")
        );
        let json_invalid: serde_json::Value =
            serde_json::from_str(&cli_invalid.render_json()).expect("valid json");
        assert_ne!(json_invalid["error_code"], "LBR-CLI-003");

        // Ordinary URL error classification must remain unchanged.
        let url_err = map_fetch_error_to_cli(&fetch::FetchError::InvalidRemoteSpec {
            spec: "ftp://example.invalid/repo".to_string(),
            kind: fetch::RemoteSpecErrorKind::UnsupportedScheme,
            reason: "unsupported remote scheme 'ftp'".to_string(),
        });
        assert_eq!(url_err.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    #[test]
    fn map_fetch_error_to_cli_guides_pull_without_nonexistent_pull_force_flag() {
        let tag_err = map_fetch_error_to_cli(&fetch::FetchError::TagConflict {
            tags: "v1.0".to_string(),
        });
        assert_eq!(
            tag_err.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert!(
            !tag_err.message().contains("--force"),
            "TagConflict pull error message must not suggest nonexistent `pull --force`: {}",
            tag_err.message()
        );
        let tag_json: serde_json::Value =
            serde_json::from_str(&tag_err.render_json()).expect("valid tag conflict json");
        let hints = tag_json["hints"].as_array().expect("tag conflict hints");
        let hint_text = hints
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            hint_text.contains("libra fetch --force") && hint_text.contains("+<src>:<dst>"),
            "unexpected TagConflict hint: {hint_text}"
        );

        let non_ff_other = map_fetch_error_to_cli(&fetch::FetchError::RefUpdateRejected {
            message: "non-fast-forward update to 'refs/heads/other' requires '+' in the refspec or --force"
                .to_string(),
        });
        assert_eq!(
            non_ff_other.stable_code(),
            StableErrorCode::ConflictOperationBlocked
        );
        assert_eq!(
            non_ff_other.message(),
            "fetch destination update rejected: non-fast-forward update to 'refs/heads/other' requires '+' in the refspec (or run 'libra fetch --force' first)"
        );

        let tag_clobber = map_fetch_error_to_cli(&fetch::FetchError::RefUpdateRejected {
            message:
                "would clobber existing tag 'refs/tags/v1' (requires '+' in the refspec or --force)"
                    .to_string(),
        });
        assert_eq!(
            tag_clobber.message(),
            "fetch destination update rejected: would clobber existing tag 'refs/tags/v1' (requires '+' in the refspec (or run 'libra fetch --force' first))"
        );

        let checked_out_non_ff = map_fetch_error_to_cli(&fetch::FetchError::RefUpdateRejected {
            message: "non-fast-forward update to 'refs/heads/main' requires '+' in the refspec"
                .to_string(),
        });
        assert!(
            checked_out_non_ff
                .message()
                .contains("requires '+' in the refspec")
                && !checked_out_non_ff.message().contains("--force"),
            "checked-out non-ff message unexpectedly mentioned --force: {}",
            checked_out_non_ff.message()
        );
    }
}
